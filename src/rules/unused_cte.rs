use crate::ast::NodeRef;
use crate::diagnostic::{Diagnostic, Severity};
use crate::rules::helpers::{find_child_of_kind, get_node_text, one_based_start};
use crate::rules::rule::Rule;

const RULE_ID: &str = "unused_cte";

/// Flags a CTE that is defined in a `WITH` clause but never referenced.
///
/// A reference from another CTE counts as a use, even when that CTE is itself
/// unused (each unused CTE is reported once, so an unused chain is reported link
/// by link as the references are removed). A recursive CTE that only refers to
/// itself is unused. Names are compared case-insensitively.
pub struct UnusedCte;

impl Rule for UnusedCte {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_node(&self, node: NodeRef<'_>, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        if node.kind() != "ASTWithClauseEntry" {
            return;
        }
        let unused = find_child_of_kind(&node, "ASTAliasedQuery").and_then(|definition| {
            let name = find_child_of_kind(&definition, "ASTIdentifier")?;
            let cte_name = get_node_text(&name, sql);
            (!is_referenced(&node, &definition, cte_name, sql)).then_some((name, cte_name))
        });
        if let Some((name, cte_name)) = unused {
            let (row, col) = one_based_start(&name);
            diagnostics.push(Diagnostic::new(
                RULE_ID,
                Severity::Warning,
                row,
                col,
                format!("CTE '{cte_name}' is defined but never used"),
            ));
        }
    }
}

/// True when a table reference named `name` appears anywhere in the query that
/// owns the `WITH` clause, outside the CTE's own body.
fn is_referenced(entry: &NodeRef<'_>, definition: &NodeRef<'_>, name: &str, sql: &str) -> bool {
    // entry -> WITH clause -> the query that owns the clause.
    let owner = entry.parent().and_then(|clause| clause.parent());
    owner.is_some_and(|owner| {
        owner.pre_order().into_iter().any(|node| {
            node.kind() == "ASTTablePathExpression"
                && refers_to(&node, name, sql)
                && !is_within(&node, definition)
        })
    })
}

/// True when the table path starts with `name`. `FROM t.items` starts with `t`
/// too, which is a field of the CTE `t` or of an alias; either way the name is
/// in use, so the CTE is not reported.
fn refers_to(table: &NodeRef<'_>, name: &str, sql: &str) -> bool {
    find_child_of_kind(table, "ASTPathExpression")
        .and_then(|path| find_child_of_kind(&path, "ASTIdentifier"))
        .is_some_and(|first| get_node_text(&first, sql).eq_ignore_ascii_case(name))
}

/// True when `node` is `ancestor` or sits inside it.
fn is_within(node: &NodeRef<'_>, ancestor: &NodeRef<'_>) -> bool {
    std::iter::successors(Some(*node), NodeRef::parent).any(|n| n.id() == ancestor.id())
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
    #[case("WITH a AS (SELECT 1 AS x) SELECT 1", 1)]
    #[case("WITH a AS (SELECT 1 AS x), b AS (SELECT 2 AS y) SELECT x FROM a", 1)]
    #[case("WITH a AS (SELECT 1 AS x), b AS (SELECT 2 AS y) SELECT 1", 2)]
    #[case("WITH a AS (SELECT 1 AS x) SELECT x FROM a", 0)]
    #[case("with a as (select 1 as x) select x from A", 0)]
    #[case("WITH a AS (SELECT 1 AS x), b AS (SELECT x FROM a) SELECT x FROM b", 0)]
    #[case("WITH a AS (SELECT 1 AS x), b AS (SELECT x FROM a) SELECT 1", 1)]
    #[case("WITH a AS (SELECT 1 AS x) SELECT x FROM t JOIN a USING (x)", 0)]
    #[case(
        "WITH a AS (SELECT 1 AS x) SELECT x FROM t WHERE x IN (SELECT x FROM a)",
        0
    )]
    #[case("WITH a AS (SELECT 1 AS x) SELECT x FROM (SELECT x FROM a)", 0)]
    #[case("WITH a AS (SELECT 1 AS x) SELECT x FROM a AS alias", 0)]
    #[case("WITH a AS (SELECT 1 AS x) SELECT 1 UNION ALL SELECT x FROM a", 0)]
    #[case("WITH a AS (SELECT 1 AS x) SELECT x FROM `proj.ds.a`", 1)]
    #[case(
        "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT n FROM r",
        0
    )]
    #[case(
        "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT 1",
        1
    )]
    #[case("SELECT x FROM (WITH a AS (SELECT 1 AS x) SELECT 1)", 1)]
    #[case("SELECT x FROM (WITH a AS (SELECT 1 AS x) SELECT x FROM a)", 0)]
    #[case("SELECT x FROM t", 0)]
    fn counts_unused_ctes(#[case] sql: &str, #[case] expected: usize) {
        assert_eq!(run_rule(&UnusedCte, sql).len(), expected, "{sql}");
    }

    #[test]
    fn warns_at_the_cte_name_naming_it() {
        let sql = "WITH a AS (SELECT 1 AS x),\n  unused AS (SELECT 2 AS y)\nSELECT x FROM a";
        let diagnostics = run_rule(&UnusedCte, sql);
        assert_eq!(diagnostics.len(), 1);
        let d = diagnostics.first().expect("one diagnostic");
        assert_eq!(d.severity(), Severity::Warning);
        assert_eq!(d.rule_id(), RULE_ID);
        assert_eq!((d.row(), d.col()), (2, 3));
        assert!(d.message().contains("unused"));
    }
}
