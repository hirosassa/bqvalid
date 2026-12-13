use std::collections::HashSet;

use crate::ast::{Ast, NodeRef};
use crate::diagnostic::Diagnostic;
use crate::rules::{
    ambiguous_or_and::AmbiguousOrAnd,
    apply_function_to_partition_column::ApplyFunctionToPartitionColumn,
    compare_table_suffix_with_subquery::CompareTableSuffixWithSubquery, cross_join::CrossJoin,
    duplicate_alias::DuplicateAlias, invalid_group_by::InvalidGroupBy,
    not_in_with_subquery::NotInWithSubquery, null_comparison::NullComparison,
    select_star::SelectStar, unnecessary_order_by::UnnecessaryOrderBy,
    unused_column_in_cte::UnusedColumnInCte, unused_cte::UnusedCte,
    use_current_date::UseCurrentDate, where_after_left_join_filter::WhereAfterLeftJoinFilter,
    wildcard_table_without_suffix_filter::WildcardTableWithoutSuffixFilter,
    window_function_without_order::WindowFunctionWithoutOrder,
};

/// A single lint rule.
///
/// Rules come in two shapes. Most react to individual syntax nodes and
/// implement [`Rule::check_node`], which the shared traversal in [`run_rules`]
/// calls once per node so every rule sees the tree in a single pre-order pass.
/// Rules that need cross-node analysis (e.g. tracking CTE columns across the
/// whole query) instead implement [`Rule::check_tree`] and walk the tree
/// themselves.
pub trait Rule {
    /// Stable identifier for the rule. Used to reference the rule in output and
    /// (in the future) in configuration and inline suppression.
    fn id(&self) -> &'static str;

    /// React to a single node visited during the shared pre-order traversal.
    /// Node-driven rules override this; the default does nothing so tree-driven
    /// rules can ignore it.
    fn check_node(&self, _node: NodeRef<'_>, _sql: &str, _diagnostics: &mut Vec<Diagnostic>) {}

    /// React to the whole tree, for rules that cannot be expressed per node.
    /// The default does nothing so node-driven rules can ignore it.
    fn check_tree(&self, _ast: &Ast, _sql: &str, _diagnostics: &mut Vec<Diagnostic>) {}

    /// Run this rule alone over `ast`. Convenience for unit tests and callers
    /// that want a single rule's diagnostics; [`run_rules`] shares one traversal
    /// across every rule instead.
    fn check(&self, ast: &Ast, sql: &str) -> Vec<Diagnostic> {
        let mut diagnostics = Vec::new();
        for node in ast.pre_order() {
            self.check_node(node, sql, &mut diagnostics);
        }
        self.check_tree(ast, sql, &mut diagnostics);
        diagnostics
    }
}

/// The registry of every enabled rule. This is the single place rules are wired
/// in: adding a rule means adding one entry here rather than editing the
/// analysis loop.
pub fn all_rules() -> Vec<Box<dyn Rule>> {
    vec![
        Box::new(ApplyFunctionToPartitionColumn),
        Box::new(CompareTableSuffixWithSubquery),
        Box::new(DuplicateAlias),
        Box::new(InvalidGroupBy),
        Box::new(UnnecessaryOrderBy),
        Box::new(UnusedColumnInCte),
        Box::new(UseCurrentDate),
        Box::new(SelectStar),
        Box::new(WildcardTableWithoutSuffixFilter),
        Box::new(NotInWithSubquery),
        Box::new(NullComparison),
        Box::new(AmbiguousOrAnd),
        Box::new(UnusedCte),
        Box::new(CrossJoin),
        Box::new(WindowFunctionWithoutOrder),
        Box::new(WhereAfterLeftJoinFilter),
    ]
}

/// The id of every registered rule. Callers use this to validate user-supplied
/// ignore lists so unknown ids can be reported rather than silently dropped.
pub fn known_rule_ids() -> HashSet<&'static str> {
    all_rules().iter().map(|r| r.id()).collect()
}

/// Run every registered rule over `ast`, see [`run_rules_ignoring`].
pub fn run_rules(ast: &Ast, sql: &str) -> Vec<Diagnostic> {
    run_rules_ignoring(ast, sql, &HashSet::new())
}

/// Run the registered rules over `tree` in a single pre-order traversal,
/// skipping any rule whose id is in `ignore`.
///
/// Node-driven rules each inspect every node during the one shared pass, rather
/// than each rule walking the whole tree on its own. Tree-driven rules run
/// afterwards. Diagnostics come out in traversal order for the node-driven
/// rules, followed by the tree-driven ones.
pub fn run_rules_ignoring(ast: &Ast, sql: &str, ignore: &HashSet<String>) -> Vec<Diagnostic> {
    let rules: Vec<Box<dyn Rule>> = all_rules()
        .into_iter()
        .filter(|rule| !ignore.contains(rule.id()))
        .collect();
    let mut diagnostics = Vec::new();

    for node in ast.pre_order() {
        for rule in &rules {
            rule.check_node(node, sql, &mut diagnostics);
        }
    }
    for rule in &rules {
        rule.check_tree(ast, sql, &mut diagnostics);
    }

    diagnostics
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
    use std::collections::HashSet;

    #[test]
    fn all_rules_have_unique_non_empty_ids() {
        let rules = all_rules();
        assert_eq!(rules.len(), 16, "every rule must be registered");

        let ids: HashSet<&str> = rules.iter().map(|r| r.id()).collect();
        assert_eq!(ids.len(), rules.len(), "rule ids must be unique");
        assert!(rules.iter().all(|r| !r.id().is_empty()), "ids must be set");
    }

    #[test]
    fn run_rules_aggregates_multiple_rules_in_a_single_pass() {
        // One query that trips two independent node-driven rules. run_rules must
        // surface both from its single shared traversal.
        let sql = "SELECT CURRENT_DATE() AS d \
                   FROM t \
                   WHERE _TABLE_SUFFIX = (SELECT MAX(suffix) FROM u)";
        let tree = parse_sql(sql);
        let diagnostics = run_rules(&tree, sql);

        assert!(
            diagnostics
                .iter()
                .any(|d| d.message().contains("CURRENT_DATE")),
            "expected a CURRENT_DATE diagnostic"
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message().contains("Full scan")),
            "expected a full-scan diagnostic"
        );
    }

    #[test]
    fn run_rules_matches_each_rules_own_output() {
        // run_rules' single pass must produce exactly the union of what each rule
        // produces on its own, so merging traversals changes performance, not
        // behaviour.
        let sql = "SELECT CURRENT_DATE() AS d \
                   FROM t \
                   WHERE _TABLE_SUFFIX = (SELECT MAX(suffix) FROM u)";
        let tree = parse_sql(sql);

        let combined: HashSet<String> = run_rules(&tree, sql)
            .iter()
            .map(ToString::to_string)
            .collect();

        let mut expected: HashSet<String> = HashSet::new();
        for rule in all_rules() {
            expected.extend(rule.check(&tree, sql).iter().map(ToString::to_string));
        }

        assert_eq!(combined, expected);
    }

    #[test]
    fn run_rules_on_clean_query_yields_nothing() {
        let sql = "SELECT id, name FROM users";
        let tree = parse_sql(sql);
        assert!(run_rules(&tree, sql).is_empty());
    }

    #[test]
    fn known_rule_ids_matches_the_registry() {
        let ids = known_rule_ids();
        assert_eq!(ids.len(), all_rules().len());
        assert!(ids.contains("use_current_date"));
        assert!(ids.contains("compare_table_suffix_with_subquery"));
    }

    #[test]
    fn run_rules_ignoring_skips_the_named_rule() {
        // This query trips use_current_date and compare_table_suffix_with_subquery.
        // Ignoring the former must drop only its diagnostic, leaving the other.
        let sql = "SELECT CURRENT_DATE() AS d \
                   FROM t \
                   WHERE _TABLE_SUFFIX = (SELECT MAX(suffix) FROM u)";
        let tree = parse_sql(sql);
        let ignore: HashSet<String> = std::iter::once("use_current_date".to_string()).collect();

        let diagnostics = run_rules_ignoring(&tree, sql, &ignore);

        assert!(
            !diagnostics
                .iter()
                .any(|d| d.message().contains("CURRENT_DATE")),
            "ignored rule must not fire"
        );
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message().contains("Full scan")),
            "other rules must still fire"
        );
    }

    #[test]
    fn run_rules_ignoring_with_empty_set_matches_run_rules() {
        let sql = "SELECT CURRENT_DATE() AS d FROM t";
        let tree = parse_sql(sql);

        let baseline: Vec<String> = run_rules(&tree, sql)
            .iter()
            .map(ToString::to_string)
            .collect();
        let ignoring: Vec<String> = run_rules_ignoring(&tree, sql, &HashSet::new())
            .iter()
            .map(ToString::to_string)
            .collect();

        assert_eq!(baseline, ignoring);
    }

    #[test]
    fn run_rules_ignoring_every_rule_yields_nothing() {
        let sql = "SELECT CURRENT_DATE() AS d \
                   FROM t \
                   WHERE _TABLE_SUFFIX = (SELECT MAX(suffix) FROM u)";
        let tree = parse_sql(sql);
        let ignore: HashSet<String> = known_rule_ids().iter().map(|s| s.to_string()).collect();

        assert!(run_rules_ignoring(&tree, sql, &ignore).is_empty());
    }
}
