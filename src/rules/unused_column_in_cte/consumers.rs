//! Whole-query scan for shapes that make dropping a CTE's columns unsafe even
//! though the usage analysis calls them unused.
//!
//! The usage analysis resolves column owners within one FROM scope (see the
//! TODO in `check`), so a CTE that is read from a nested scope, through `*`, or
//! through PIVOT/UNPIVOT may have columns it cannot see being used.

use std::collections::{HashMap, HashSet};

use crate::ast::{Ast, NodeRef};
use crate::rules::helpers::get_node_text;

use super::utils::{self, normalize_name};

/// Kinds that open a nested query scope.
const SUBQUERY_KINDS: [&str; 3] = [
    "ASTExpressionSubquery",
    "ASTTableSubquery",
    "ASTInExpression",
];

#[derive(Debug, Default)]
pub struct ConsumerScan {
    /// Normalized names of CTEs whose columns must not be removed.
    pub blocked_ctes: HashSet<String>,
    /// Normalized identifiers mentioned inside any subquery; a column with such a
    /// name may be a correlated reference the analysis did not attribute.
    pub subquery_names: HashSet<String>,
}

pub fn scan(ast: &Ast, sql: &str) -> ConsumerScan {
    let mut found = ConsumerScan::default();
    let mut aliases: HashMap<String, String> = HashMap::new();
    let mut tables: HashSet<String> = HashSet::new();
    let mut bare_names: HashSet<String> = HashSet::new();
    for node in ast.pre_order() {
        match node.kind() {
            "ASTTablePathExpression" => {
                scan_table_reference(&node, sql, &mut found);
                record_table(&node, sql, &mut tables, &mut aliases);
            }
            "ASTPathExpression" => record_bare_name(&node, sql, &mut bare_names),
            "ASTSelectList" => scan_select_list(&node, sql, &mut found),
            kind if SUBQUERY_KINDS.contains(&kind) => {
                found.subquery_names.extend(
                    node.pre_order()
                        .into_iter()
                        .filter(|n| n.kind() == "ASTIdentifier")
                        .map(|n| normalize_name(get_node_text(&n, sql))),
                );
            }
            _ => {}
        }
    }
    // A bare name that is a CTE (or an alias of one) used as a value is a
    // whole-row reference: the row's contents depend on every column.
    for name in bare_names {
        if let Some(table) = aliases.get(&name) {
            found.blocked_ctes.insert(table.clone());
        } else if tables.contains(&name) {
            found.blocked_ctes.insert(name);
        }
    }
    found
}

/// Remember the table name, and `alias -> table` when it has an alias.
fn record_table(
    node: &NodeRef<'_>,
    sql: &str,
    tables: &mut HashSet<String>,
    aliases: &mut HashMap<String, String>,
) {
    let table = node
        .named_child(0)
        .filter(|first| first.kind() == "ASTPathExpression")
        .map(|first| normalize_name(get_node_text(&first, sql)));
    let alias = node
        .children()
        .iter()
        .find(|c| c.kind() == "ASTAlias")
        .and_then(|a| a.named_children().into_iter().last())
        .map(|a| normalize_name(get_node_text(&a, sql)));
    if let Some(table) = &table {
        tables.insert(table.clone());
    }
    if let Some((table, alias)) = table.zip(alias) {
        aliases.insert(alias, table);
    }
}

/// Collect single-identifier paths used as expressions (not as a table name).
fn record_bare_name(node: &NodeRef<'_>, sql: &str, bare_names: &mut HashSet<String>) {
    let in_table_position = node
        .parent()
        .is_some_and(|p| p.kind() == "ASTTablePathExpression");
    if !in_table_position && node.children().len() == 1 {
        bare_names.insert(normalize_name(get_node_text(node, sql)));
    }
}

/// A CTE read through PIVOT/UNPIVOT (which groups by the remaining columns) or
/// from inside a nested scope is out of reach of the usage analysis.
fn scan_table_reference(node: &NodeRef<'_>, sql: &str, found: &mut ConsumerScan) {
    let Some(name) = node
        .named_child(0)
        .filter(|first| first.kind() == "ASTPathExpression")
        .map(|first| normalize_name(get_node_text(&first, sql)))
    else {
        return;
    };
    let pivoted = node
        .children()
        .iter()
        .any(|c| matches!(c.kind(), "ASTPivotClause" | "ASTUnpivotClause"));
    if pivoted || is_in_subquery(node) {
        found.blocked_ctes.insert(name);
    }
}

/// `SELECT *` over a CTE exposes every column to whatever reads the result, so
/// the source CTE keeps all of them.
fn scan_select_list(node: &NodeRef<'_>, sql: &str, found: &mut ConsumerScan) {
    if !node.children().iter().any(utils::is_star_select_item) {
        return;
    }
    let (tables, _) = utils::extract_table(node.next_named_sibling(), sql);
    found
        .blocked_ctes
        .extend(tables.iter().map(|t| normalize_name(t)));
}

fn is_in_subquery(node: &NodeRef<'_>) -> bool {
    let mut current = node.parent();
    while let Some(parent) = current {
        if SUBQUERY_KINDS.contains(&parent.kind()) {
            return true;
        }
        current = parent.parent();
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
    use crate::rules::helpers::parse_sql;
    use rstest::rstest;

    fn blocked(sql: &str) -> Vec<String> {
        let mut names: Vec<String> = scan(&parse_sql(sql), sql)
            .blocked_ctes
            .into_iter()
            .collect();
        names.sort();
        names
    }

    // PIVOT groups by every remaining column, so dropping one changes row counts.
    #[rstest]
    #[case("with a as (select k, v from t) select * from a pivot (sum(v) for k in ('x'))", vec!["a"])]
    #[case("with a as (select x, y from t) select * from a unpivot (v for k in (x, y))", vec!["a"])]
    #[case("with a as (select x from t), b as (select * from a) select x from b", vec!["a"])]
    #[case("with a as (select x from t) select q.x from (select x from a) q", vec!["a"])]
    #[case("with a as (select x from t) select (select max(x) from a)", vec!["a"])]
    #[case("with a as (select x from t) select x from a where x in (select x from a)", vec!["a"])]
    // reading a CTE in the same scope it is defined for is the supported shape
    #[case("with a as (select x from t) select x from a", vec![])]
    #[case("with a as (select x from t), b as (select x from a) select x from b", vec![])]
    // names are matched case-insensitively
    #[case("with A as (select x from t), b as (select * from a) select x from b", vec!["a"])]
    fn finds_blocking_consumers(#[case] sql: &str, #[case] expected: Vec<&str>) {
        assert_eq!(blocked(sql), expected, "{sql}");
    }

    #[rstest]
    #[case("with c as (select x from t) select to_json_string(c) from c", vec!["c"])]
    #[case("with c as (select x from t) select x from c where c is not null", vec!["c"])]
    #[case("with c as (select x from t) select to_json_string(q) from c as q", vec!["c"])]
    // a qualified column reference is not a whole-row reference
    #[case("with c as (select x from t) select c.x from c", vec![])]
    fn finds_whole_row_references(#[case] sql: &str, #[case] expected: Vec<&str>) {
        assert_eq!(blocked(sql), expected, "{sql}");
    }

    #[test]
    fn identifiers_inside_subqueries_are_collected() {
        let sql = "with a as (select x from t) select y from a where exists (select 1 from u where u.z = a.x)";
        let names = scan(&parse_sql(sql), sql).subquery_names;
        assert!(
            ["z", "x", "u"].iter().all(|n| names.contains(*n)),
            "{names:?}"
        );
        assert!(!names.contains("y"));
    }
}
