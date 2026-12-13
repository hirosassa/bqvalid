pub mod ambiguous_or_and;
pub mod apply_function_to_partition_column;
pub mod compare_table_suffix_with_subquery;
pub mod cross_join;
pub mod duplicate_alias;
pub mod helpers;
pub mod invalid_group_by;
pub mod not_in_with_subquery;
pub mod null_comparison;
pub mod rule;
pub mod select_star;
pub mod unnecessary_order_by;
pub mod unused_column_in_cte;
pub mod unused_cte;
pub mod use_current_date;
pub mod wildcard_table_without_suffix_filter;
pub mod window_function_without_order;

pub use rule::{Rule, all_rules, known_rule_ids, run_rules, run_rules_ignoring};
