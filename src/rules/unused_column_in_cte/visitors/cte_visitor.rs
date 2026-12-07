use crate::ast::{NodeRef, Point};
use crate::rules::helpers::{find_child_of_kind, get_node_text};
use crate::rules::unused_column_in_cte::{
    autofix::CteSelectFacts,
    context::AnalysisContext,
    models::{ColumnInfo, SelectItem},
    utils::{self, normalize_name},
    visitor::NodeVisitor,
};

/// Visitor for collecting CTE definitions
pub struct CteVisitor;

impl NodeVisitor for CteVisitor {
    fn visit(&self, node: NodeRef<'_>, context: &mut AnalysisContext) {
        // A CTE definition: `ASTAliasedQuery` on googlesql.
        if node.kind() != "ASTAliasedQuery" {
            return;
        }

        let sql = context.sql();
        let cte_name = utils::get_cte_name(&node, sql).to_string();

        // Find the SELECT (or the query wrapper around it) that defines this CTE.
        // googlesql wraps the SELECT in an `ASTQuery`.
        let query_node = node
            .named_children()
            .into_iter()
            .find(|child| matches!(child.kind(), "ASTSelect" | "ASTQuery"));

        if let Some(query) = query_node {
            let select_node = if query.kind() == "ASTQuery" {
                find_child_of_kind(&query, "ASTSelect")
            } else {
                Some(query)
            };

            if let Some(sel) = select_node {
                // Find the select_list within this SELECT
                if let Some(select_list) = find_child_of_kind(&sel, "ASTSelectList") {
                    let columns =
                        extract_columns(&select_list, sql, &cte_name, &context.cte_columns);
                    let facts = select_facts(&node, &query, &sel, &select_list, sql);
                    context.add_cte(cte_name.clone(), columns);
                    context.add_cte_select(cte_name, facts);
                }
            }
        }
    }
}

/// Extract columns from a select_list node.
///
/// Callers always pass the CTE's `select_list`, so this handles that node
/// directly rather than recursing.
fn extract_columns(
    node: &NodeRef<'_>,
    sql: &str,
    cte_name: &str,
    cte_columns: &std::collections::HashMap<String, Vec<ColumnInfo>>,
) -> Vec<ColumnInfo> {
    let mut columns = Vec::new();

    if node.kind() != "ASTSelectList" {
        return columns;
    }

    let from = node.next_named_sibling();
    let (tables, alias_map) = utils::extract_table(from, sql);
    let resolver = utils::TableResolver::new(&tables, &alias_map, cte_columns);

    let mut index = 0usize;
    for child in node.children() {
        // The star check comes first: on googlesql a `*` is itself an
        // `ASTSelectColumn`, which would otherwise match the column branch.
        if utils::is_star_select_item(&child) {
            let position = child.start_position();
            columns.extend(expand_asterisk(position, &tables, cte_columns));
        } else if child.kind() == "ASTSelectColumn" {
            let item = SelectItem {
                cte: cte_name.to_string(),
                index,
            };
            let column_info = extract_column_info_from_select_expression(&child, sql, &resolver)
                .with_select_item(item);
            columns.push(column_info);
        }
        if child.kind() == "ASTSelectColumn" {
            index = index.saturating_add(1);
        }
    }

    columns
}

/// Clause kinds whose column mentions pin a select item in place: dropping the
/// item would either break the clause or change what it computes.
const PINNING_CLAUSES: [&str; 7] = [
    "ASTGroupBy",
    "ASTHaving",
    "ASTQualify",
    "ASTOrderBy",
    "ASTWindowClause",
    "ASTWindowSpecification",
    "ASTPartitionBy",
];

/// Collect what the autofix must know about this CTE's select list.
fn select_facts(
    cte: &NodeRef<'_>,
    query: &NodeRef<'_>,
    select: &NodeRef<'_>,
    select_list: &NodeRef<'_>,
    sql: &str,
) -> CteSelectFacts {
    let items = select_list
        .children()
        .iter()
        .filter(|c| c.kind() == "ASTSelectColumn")
        .map(NodeRef::byte_range)
        .collect();

    // Anything between `SELECT` and the list (DISTINCT, ALL, AS STRUCT/VALUE, or
    // even a comment) can make the item set part of the result's meaning.
    let head = sql
        .get(select.start_byte()..select_list.start_byte())
        .unwrap_or_default();
    let plain_select = head.trim().eq_ignore_ascii_case("select");

    // Deleting the span between items would also delete any comment inside it.
    let has_comment = sql
        .get(select_list.byte_range())
        .is_some_and(|list| ["--", "/*", "#"].iter().any(|m| list.contains(m)));
    // Without GROUP BY an aggregate select list collapses the input to one row;
    // dropping the aggregate items would turn it into one row per input row.
    let collapses_rows = find_child_of_kind(select, "ASTGroupBy").is_none()
        && select_list
            .pre_order()
            .iter()
            .any(|n| n.kind() == "ASTFunctionCall" && is_aggregate_call(n, sql));

    let mut blocked = !plain_select || has_comment || collapses_rows || is_recursive_with(cte, sql);
    let mut protected_names = std::collections::HashSet::new();
    for node in query.pre_order() {
        match node.kind() {
            // GROUP BY ALL groups by the non-aggregate items themselves.
            "ASTGroupByAll" => blocked = true,
            kind if PINNING_CLAUSES.contains(&kind) => {
                for inner in node.pre_order() {
                    match inner.kind() {
                        // Ordinals address select items by position.
                        "ASTIntLiteral" if matches!(kind, "ASTGroupBy" | "ASTOrderBy") => {
                            blocked = true;
                        }
                        "ASTIdentifier" => {
                            protected_names.insert(normalize_name(get_node_text(&inner, sql)));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    CteSelectFacts {
        items,
        protected_names,
        blocked,
    }
}

/// True when a function call names an aggregate. Deliberately broad: a false
/// positive only withholds a fix.
fn is_aggregate_call(call: &NodeRef<'_>, sql: &str) -> bool {
    let Some(name) = call.named_child(0) else {
        return false;
    };
    let name = get_node_text(&name, sql).to_lowercase();
    let name = name.rsplit('.').next().unwrap_or_default();
    matches!(
        name,
        "count" | "countif" | "sum" | "avg" | "min" | "max" | "any_value" | "corr"
    ) || name.contains("_agg")
        || name.starts_with("approx_")
        || name.starts_with("bit_")
        || name.starts_with("stddev")
        || name.starts_with("var_")
        || name.starts_with("variance")
        || name.starts_with("covar_")
        || name.starts_with("logical_")
        || name.starts_with("percentile_")
}

/// True when the CTE belongs to a `WITH RECURSIVE` clause.
fn is_recursive_with(cte: &NodeRef<'_>, sql: &str) -> bool {
    let mut current = cte.parent();
    while let Some(parent) = current {
        if parent.kind() == "ASTWithClause" {
            return sql
                .get(..parent.start_byte())
                .is_some_and(|head| head.trim_end().to_lowercase().ends_with("recursive"));
        }
        current = parent.parent();
    }
    false
}

/// Extract column information from a select_expression node
fn extract_column_info_from_select_expression(
    select_expr: &NodeRef<'_>,
    sql: &str,
    resolver: &utils::TableResolver,
) -> ColumnInfo {
    // Check if there's an alias child (`ASTAlias`)
    let as_alias_node = select_expr
        .children()
        .into_iter()
        .find(|n| n.kind() == "ASTAlias");

    // Extract column information (with or without alias)
    let (column, original_column, source_column) = as_alias_node.map_or_else(
        || extract_column_name_without_alias(select_expr, sql),
        |alias_node| extract_alias_info(&alias_node, select_expr, sql),
    );

    // Resolve the table for this column
    let table = resolver.resolve(&original_column);

    ColumnInfo::new(
        Some(table),
        column,
        source_column,
        select_expr.start_position().row,
        select_expr.start_position().column,
    )
}

/// Extract column name information when there is no alias
fn extract_column_name_without_alias(
    select_expr: &NodeRef<'_>,
    sql: &str,
) -> (String, String, Option<String>) {
    let expr = get_node_text(select_expr, sql).to_string();
    let column_name = utils::extract_column_name(&expr).to_string();
    let source = if column_name != expr {
        Some(column_name.clone())
    } else {
        None
    };
    (column_name, expr, source)
}

/// Extract alias information from an as_alias node
fn extract_alias_info(
    alias_node: &NodeRef<'_>,
    select_expr: &NodeRef<'_>,
    sql: &str,
) -> (String, String, Option<String>) {
    // Extract alias name from as_alias node (last named child)
    let alias_name = alias_node
        .named_children()
        .into_iter()
        .last()
        .map(|n| get_node_text(&n, sql).to_string())
        .unwrap_or_default();

    // Extract original column (first named child of select_expression)
    let original = select_expr
        .named_child(0)
        .map(|n| get_node_text(&n, sql).to_string())
        .unwrap_or_else(|| alias_name.clone());

    // source_column is the base column name without table prefix
    let source = utils::extract_column_name(&original).to_string();
    (alias_name, original, Some(source))
}

/// Expand SELECT * into individual columns
fn expand_asterisk(
    position: Point,
    cte_names: &[String],
    cte_columns: &std::collections::HashMap<String, Vec<ColumnInfo>>,
) -> Vec<ColumnInfo> {
    let mut expanded_columns = Vec::new();
    for cte_name in cte_names {
        if let Some(cols) = cte_columns.get(cte_name) {
            for col in cols {
                let mut cloned_col = col.clone();
                cloned_col.table_name = Some(cte_name.clone());
                cloned_col.row = position.row.saturating_add(1);
                cloned_col.col = position.column.saturating_add(1);
                // The copy has no select item of its own; keeping the source's
                // would make a fix edit the wrong CTE.
                cloned_col.select_item = None;
                expanded_columns.push(cloned_col);
            }
        }
    }
    expanded_columns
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

    #[test]
    fn test_cte_visitor() {
        let sql = "WITH cte1 AS (SELECT col1, col2 FROM table1) SELECT * FROM cte1";
        let ast = parse_sql(sql);
        let mut context = AnalysisContext::new(sql);

        let visitor = CteVisitor;

        // Visit all nodes
        for node in ast.pre_order() {
            visitor.visit(node, &mut context);
        }

        assert!(context.has_cte("cte1"));
        let columns = context.get_cte_columns("cte1").unwrap();
        assert_eq!(columns.len(), 2);
        assert_eq!(columns[0].column_name, "col1");
        assert_eq!(columns[1].column_name, "col2");
    }

    #[test]
    fn test_cte_visitor_with_aliases() {
        let sql = "WITH cte1 AS (SELECT col1 AS alias1, col2 AS alias2, col3 FROM table1) SELECT * FROM cte1";
        let ast = parse_sql(sql);
        let mut context = AnalysisContext::new(sql);

        let visitor = CteVisitor;

        for node in ast.pre_order() {
            visitor.visit(node, &mut context);
        }

        assert!(context.has_cte("cte1"));
        let columns = context.get_cte_columns("cte1").unwrap();
        assert_eq!(columns.len(), 3);
        assert_eq!(columns[0].column_name, "alias1");
        assert_eq!(columns[0].original_column_name, Some("col1".to_string()));
        assert_eq!(columns[1].column_name, "alias2");
        assert_eq!(columns[1].original_column_name, Some("col2".to_string()));
        assert_eq!(columns[2].column_name, "col3");
    }

    #[test]
    fn test_cte_visitor_with_select_star() {
        let sql = "WITH cte1 AS (SELECT col1, col2, col3 FROM table1), \
                   cte2 AS (SELECT * FROM cte1) \
                   SELECT * FROM cte2";
        let ast = parse_sql(sql);
        let mut context = AnalysisContext::new(sql);

        let visitor = CteVisitor;

        for node in ast.pre_order() {
            visitor.visit(node, &mut context);
        }

        // cte1 should have 3 columns
        assert!(context.has_cte("cte1"));
        let columns1 = context.get_cte_columns("cte1").unwrap();
        assert_eq!(columns1.len(), 3);

        // cte2 should expand SELECT * from cte1, so it should also have 3 columns
        assert!(context.has_cte("cte2"));
        let columns2 = context.get_cte_columns("cte2").unwrap();
        assert_eq!(columns2.len(), 3);
        assert_eq!(columns2[0].column_name, "col1");
        assert_eq!(columns2[1].column_name, "col2");
        assert_eq!(columns2[2].column_name, "col3");
    }

    #[test]
    fn test_cte_visitor_multiple_ctes() {
        let sql = "WITH \
                   cte1 AS (SELECT id, name FROM users), \
                   cte2 AS (SELECT user_id, email FROM contacts), \
                   cte3 AS (SELECT order_id, amount FROM orders) \
                   SELECT * FROM cte1";
        let ast = parse_sql(sql);
        let mut context = AnalysisContext::new(sql);

        let visitor = CteVisitor;

        for node in ast.pre_order() {
            visitor.visit(node, &mut context);
        }

        // All three CTEs should be collected
        assert!(context.has_cte("cte1"));
        assert!(context.has_cte("cte2"));
        assert!(context.has_cte("cte3"));

        let columns1 = context.get_cte_columns("cte1").unwrap();
        assert_eq!(columns1.len(), 2);
        assert_eq!(columns1[0].column_name, "id");
        assert_eq!(columns1[1].column_name, "name");

        let columns2 = context.get_cte_columns("cte2").unwrap();
        assert_eq!(columns2.len(), 2);
        assert_eq!(columns2[0].column_name, "user_id");
        assert_eq!(columns2[1].column_name, "email");

        let columns3 = context.get_cte_columns("cte3").unwrap();
        assert_eq!(columns3.len(), 2);
        assert_eq!(columns3[0].column_name, "order_id");
        assert_eq!(columns3[1].column_name, "amount");
    }

    #[test]
    fn test_cte_visitor_with_qualified_names() {
        let sql = "WITH cte1 AS (SELECT t.col1, t.col2 FROM table1 t) SELECT * FROM cte1";
        let ast = parse_sql(sql);
        let mut context = AnalysisContext::new(sql);

        let visitor = CteVisitor;

        for node in ast.pre_order() {
            visitor.visit(node, &mut context);
        }

        assert!(context.has_cte("cte1"));
        let columns = context.get_cte_columns("cte1").unwrap();
        assert_eq!(columns.len(), 2);
        // Qualified names should be simplified to just column names
        assert_eq!(columns[0].column_name, "col1");
        assert_eq!(columns[1].column_name, "col2");
    }

    #[test]
    fn test_cte_visitor_mixed_columns_and_star() {
        let sql = "WITH cte1 AS (SELECT col1, col2 FROM table1), \
                   cte2 AS (SELECT *, col3 FROM cte1, table2) \
                   SELECT * FROM cte2";
        let ast = parse_sql(sql);
        let mut context = AnalysisContext::new(sql);

        let visitor = CteVisitor;

        for node in ast.pre_order() {
            visitor.visit(node, &mut context);
        }

        assert!(context.has_cte("cte1"));
        assert!(context.has_cte("cte2"));

        let columns2 = context.get_cte_columns("cte2").unwrap();
        // Should have columns from cte1 (col1, col2) plus col3
        assert!(columns2.len() >= 3);
    }

    fn facts_of(sql: &str, cte: &str) -> CteSelectFacts {
        let ast = parse_sql(sql);
        let mut context = AnalysisContext::new(sql);
        for node in ast.pre_order() {
            CteVisitor.visit(node, &mut context);
        }
        context.cte_selects.get(cte).unwrap().clone()
    }

    #[test]
    fn select_item_records_cte_and_position_for_each_column() {
        let sql = "WITH c AS (SELECT a, b AS x, t.d FROM t) SELECT 1 FROM c";
        let ast = parse_sql(sql);
        let mut context = AnalysisContext::new(sql);
        for node in ast.pre_order() {
            CteVisitor.visit(node, &mut context);
        }
        let positions: Vec<_> = context
            .get_cte_columns("c")
            .unwrap()
            .iter()
            .map(|c| c.select_item.clone().unwrap())
            .map(|i| (i.cte, i.index))
            .collect();
        assert_eq!(
            positions,
            vec![("c".into(), 0), ("c".into(), 1), ("c".into(), 2)]
        );
        let facts = facts_of(sql, "c");
        let texts: Vec<_> = facts
            .items
            .iter()
            .map(|r| sql.get(r.clone()).unwrap())
            .collect();
        assert_eq!(texts, ["a", "b AS x", "t.d"]);
    }

    #[test]
    fn star_expansion_has_no_select_item_but_still_counts_as_an_item() {
        let sql = "WITH a AS (SELECT x FROM t), b AS (SELECT *, y FROM a) SELECT 1 FROM b";
        let ast = parse_sql(sql);
        let mut context = AnalysisContext::new(sql);
        for node in ast.pre_order() {
            CteVisitor.visit(node, &mut context);
        }
        let b = context.get_cte_columns("b").unwrap();
        let expanded = b.iter().find(|c| c.column_name == "x").unwrap();
        assert!(expanded.select_item.is_none());
        let own = b.iter().find(|c| c.column_name == "y").unwrap();
        assert_eq!(own.select_item.as_ref().unwrap().index, 1);
        assert_eq!(facts_of(sql, "b").items.len(), 2);
    }

    #[rstest::rstest]
    #[case::plain("WITH c AS (SELECT a, b FROM t) SELECT 1 FROM c", false)]
    #[case::distinct("WITH c AS (SELECT DISTINCT a, b FROM t) SELECT 1 FROM c", true)]
    #[case::as_struct("WITH c AS (SELECT AS STRUCT a, b FROM t) SELECT 1 FROM c", true)]
    #[case::group_by_ordinal(
        "WITH c AS (SELECT a, count(*) n FROM t GROUP BY 1) SELECT 1 FROM c",
        true
    )]
    #[case::group_by_all(
        "WITH c AS (SELECT a, count(*) n FROM t GROUP BY ALL) SELECT 1 FROM c",
        true
    )]
    #[case::order_by_ordinal("WITH c AS (SELECT a, b FROM t ORDER BY 1) SELECT 1 FROM c", true)]
    #[case::group_by_named(
        "WITH c AS (SELECT a, count(*) n FROM t GROUP BY a) SELECT 1 FROM c",
        false
    )]
    #[case::aggregate_without_group_by(
        "WITH c AS (SELECT count(*) n, 1 one FROM t) SELECT 1 FROM c",
        true
    )]
    #[case::aggregate_with_group_by_in_subquery_only(
        "WITH c AS (SELECT count(*) n FROM (SELECT a FROM t GROUP BY a)) SELECT 1 FROM c",
        true
    )]
    #[case::scalar_function("WITH c AS (SELECT upper(a) u, b FROM t) SELECT 1 FROM c", false)]
    #[case::qualified_aggregate(
        "WITH c AS (SELECT approx_count_distinct(a) n, 1 one FROM t) SELECT 1 FROM c",
        true
    )]
    #[case::block_comment("WITH c AS (SELECT a, /* why */ b FROM t) SELECT 1 FROM c", true)]
    #[case::line_comment("WITH c AS (SELECT a, -- why\n b FROM t) SELECT 1 FROM c", true)]
    #[case::recursive("WITH RECURSIVE c AS (SELECT a, b FROM t) SELECT 1 FROM c", true)]
    #[case::comment_after_list("WITH c AS (SELECT a, b FROM t -- tail\n) SELECT 1 FROM c", false)]
    fn cte_shape_blocking(#[case] sql: &str, #[case] blocked: bool) {
        assert_eq!(facts_of(sql, "c").blocked, blocked, "{sql}");
    }

    #[test]
    fn clause_mentions_are_collected_case_insensitively() {
        let sql = "WITH c AS (SELECT a, b, c1, d, sum(a) OVER (PARTITION BY `Pcol`) s \
                   FROM t WHERE w > 1 GROUP BY a HAVING Hv > 1 WINDOW w2 AS (ORDER BY ocol)) \
                   SELECT 1 FROM c";
        let names = facts_of(sql, "c").protected_names;
        for pinned in ["a", "pcol", "hv", "ocol"] {
            assert!(names.contains(pinned), "{pinned} missing from {names:?}");
        }
        // plain select items and WHERE are not pinning clauses
        assert!(!names.contains("b") && !names.contains("w"), "{names:?}");
    }

    #[test]
    fn duplicate_cte_names_block_both() {
        let sql = "WITH c AS (SELECT a FROM t) SELECT a FROM (WITH c AS (SELECT a FROM u) SELECT a FROM c)";
        assert!(facts_of(sql, "c").blocked);
    }
}
