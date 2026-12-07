// Visitor-based implementation modules
mod autofix;
mod consumers;
mod context;
mod graph;
mod models;
mod utils;
mod visitor;
mod visitors;

use crate::ast::Ast;
use crate::diagnostic::{Diagnostic, Severity};
use crate::fix::{Edit, Fix};
use crate::rules::rule::Rule;

use autofix::{Candidate, removable_items, removal_edits};
use consumers::ConsumerScan;
use context::AnalysisContext;
use models::ColumnInfo;
use std::collections::{BTreeMap, HashMap};
use utils::normalize_name;
use visitor::NodeVisitor;
use visitors::{
    CteVisitor, PivotVisitor, QualifyVisitor, SelectStarVisitor, SelectVisitor, WhereVisitor,
};

const RULE_ID: &str = "unused_column_in_cte";

/// Flags columns defined in a CTE but never referenced afterwards.
///
/// This rule needs cross-node analysis (which CTE columns get used anywhere in
/// the query), so it walks the tree itself via [`Rule::check_tree`] rather than
/// reacting to individual nodes in the shared traversal.
pub struct UnusedColumnInCte;

impl Rule for UnusedColumnInCte {
    fn id(&self) -> &'static str {
        RULE_ID
    }

    fn check_tree(&self, ast: &Ast, sql: &str, diagnostics: &mut Vec<Diagnostic>) {
        diagnostics.extend(check(ast, sql));
    }
}

pub fn check(ast: &Ast, sql: &str) -> Vec<Diagnostic> {
    let mut context = AnalysisContext::new(sql);

    let cte_visitor = CteVisitor;
    let select_star_visitor = SelectStarVisitor;
    let select_visitor = SelectVisitor::new();
    let where_visitor = WhereVisitor;
    let qualify_visitor = QualifyVisitor;
    let pivot_visitor = PivotVisitor;

    // Single-pass traversal with all visitors
    // Note: DistinctVisitor removed - DISTINCT doesn't make all CTE columns used,
    // only the columns in the SELECT clause are affected by DISTINCT
    //
    // TODO(future): usage detection is still per-clause and resolves column
    // owners within one FROM scope. Two known gaps remain and can cause false
    // positives/negatives; they need cross-scope analysis and are out of scope
    // here:
    //   - Correlated subqueries: a reference to an outer-scope CTE column from
    //     inside a nested subquery is not attributed to that outer CTE.
    //   - Multi-level aliasing: `t.col` where `t` aliases a derived table/
    //     subquery is not resolved back to the underlying CTE column.
    for node in ast.pre_order() {
        cte_visitor.visit(node, &mut context);
        select_star_visitor.visit(node, &mut context);
        select_visitor.visit(node, &mut context);
        where_visitor.visit(node, &mut context);
        qualify_visitor.visit(node, &mut context);
        pivot_visitor.visit(node, &mut context);
    }

    let unused = context.collect_unused();
    let mut edits = if unused.iter().any(|c| c.select_item.is_some()) {
        removal_edits_by_item(&context, &unused, &consumers::scan(ast, sql))
    } else {
        HashMap::new()
    };

    unused
        .into_iter()
        .map(|col| {
            let edit = col
                .select_item
                .as_ref()
                .and_then(|item| edits.remove(&(item.cte.clone(), item.index)));
            let diagnostic = Diagnostic::new(
                RULE_ID,
                Severity::Warning,
                col.row,
                col.col,
                format!("Unused column: {}", col.column_name),
            );
            match edit {
                Some(edit) => diagnostic.with_fix(Fix::new(vec![edit])),
                None => diagnostic,
            }
        })
        .collect()
}

/// For every unused column that can be dropped without changing results, the
/// edit that drops it, keyed by (CTE name, select-list position).
///
/// Edits of one CTE are planned together so removing neighbouring items never
/// doubles or strands a comma.
fn removal_edits_by_item(
    context: &AnalysisContext,
    unused: &[ColumnInfo],
    consumers: &ConsumerScan,
) -> HashMap<(String, usize), Edit> {
    let mut candidates: BTreeMap<&str, Vec<Candidate>> = BTreeMap::new();
    for col in unused {
        if let Some(item) = &col.select_item {
            let names = std::iter::once(col.column_name.clone())
                .chain(col.original_column_name.clone())
                .collect();
            candidates.entry(&item.cte).or_default().push(Candidate {
                index: item.index,
                names,
            });
        }
    }

    let mut edits = HashMap::new();
    for (cte, cte_candidates) in candidates {
        let Some(base) = context.cte_selects.get(cte) else {
            continue;
        };
        let mut facts = base.clone();
        facts.blocked |= consumers.blocked_ctes.contains(&normalize_name(cte));
        facts
            .protected_names
            .extend(consumers.subquery_names.iter().cloned());

        let removable = removable_items(&facts, &cte_candidates);
        for (index, edit) in removal_edits(&facts, &removable) {
            edits.insert((cte.to_string(), index), edit);
        }
    }
    edits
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

    /// Each case pairs an inline query with the column names expected to be
    /// reported as unused.
    #[rstest]
    #[case(
        "\
with data1 as (
  select
    column1,
    column2,
    unused_column1
  from
    table1
), data2 as (
  select
    column3,
    unused_column2
  from
    table2
), data3 as (
  select
    column1,
    column2,
    column3
  from
    data1
  left outer join
    data2
  on
    data1.column1 = data2.column3
)
select
  *
from
  data3
",
        vec!["unused_column1", "unused_column2"]
    )]
    // column1 is renamed to unique_id and used; column2 and unused_column are not.
    #[case(
        "\
with
  cte1 as (
    select
      column1 as unique_id,
      column2,
      unused_column
    from
      source_table
  )
select
  unique_id,
  count(*)
from
  cte1
group by
  unique_id
",
        vec!["column2", "unused_column"]
    )]
    // Columns used as window/aggregate function arguments are used; only
    // unused_field is unused.
    #[case(
        "\
with
aggregated_data as (
  select
    category,
    version,
    unused_field,
    count(1) as user_count
  from
    source_table
  group by
    category,
    version
),
cumulative_data as (
  select
    category,
    version,
    user_count,
    sum(user_count) over (
      partition by category
      order by version desc
    ) as cumulative_count
  from
    aggregated_data
),
total_data as (
  select
    category,
    sum(user_count) as total_count
  from
    cumulative_data
  group by
    category
)
select
  cd.category,
  cd.version,
  cd.cumulative_count,
  td.total_count
from
  cumulative_data cd
  inner join total_data td on cd.category = td.category
",
        vec!["unused_field"]
    )]
    #[case(
        "\
with data1 as (
  select
    id,
    name,
    unused_field
  from
    table1
), data2 as (
  select
    id,
    amount
  from
    table2
), joined_data as (
  select
    data1.name,
    data2.amount
  from
    data1
  inner join
    data2
  on
    data1.id = data2.id
)
select
  *
from
  joined_data
",
        vec!["unused_field"]
    )]
    #[case(
        "\
with data1 as (
  select
    id,
    name,
    unused_field1,
    unused_field2
  from
    table1
), data2 as (
  select
    id,
    amount,
    unused_amount_field
  from
    table2
), data3 as (
  select
    id,
    price,
    unused_price_field,
    another_unused
  from
    table3
), joined_data as (
  select
    data1.id,
    data1.name,
    data2.amount,
    data3.price
  from
    data1
  inner join
    data2
  on
    data1.id = data2.id
  inner join
    data3
  on
    data1.id = data3.id
)
select
  *
from
  joined_data
",
        vec![
            "unused_field1",
            "unused_field2",
            "unused_amount_field",
            "unused_price_field",
            "another_unused"
        ]
    )]
    // Aliased columns traced through multiple CTEs.
    #[case(
        "\
with
  cte1 as (
    select
      id as user_id,
      name as user_name,
      email,
      unused_field1
    from
      users_table
  ),
  cte2 as (
    select
      user_id as uid,
      user_name,
      unused_field2
    from
      cte1
  )
select
  uid,
  user_name
from
  cte2
",
        vec!["email", "unused_field1", "unused_field2"]
    )]
    // Table aliases without AS keyword; id and name are unused.
    #[case(
        "\
with
  source_data as (
    select
      id,
      name,
      category,
      value
    from
      base_table
  ),
  filtered_data as (
    select
      category,
      value
    from
      source_data sd
  )
select
  fd.category,
  fd.value
from
  filtered_data fd
order by
  category
",
        vec!["id", "name"]
    )]
    #[case(
        "\
with
dim_contract as (
  select distinct -- コメント
    team_id
    , start_date
    , end_date
    , contract_type
    , base_fee
    , account_fee
    , free_account_count
  from `project`.`dataset`.`dim_contract`
  where
    team_id is not null
    and start_date is not null
    and contract_type = '無償提供'
)

select
  team_id,
  start_date,
  end_date
from
  dim_contract
",
        vec!["contract_type", "base_fee", "account_fee", "free_account_count"]
    )]
    // Columns used in QUALIFY with SELECT * are used; only unused_field is unused.
    #[case(
        "\
with
  source_data as (
    select
      id,
      category,
      value,
      unused_field
    from
      base_table
  ),
  merged_data as (
    select
      id,
      category,
      value,
      concat(id, '-', category) as composite_key
    from
      source_data
  ),
  final as (
    select
      *
    from
      merged_data
    qualify
      row_number() over(partition by composite_key) = 1
  )
select
  *
from
  final
",
        vec!["unused_field"]
    )]
    // select * from a joined table still reports the columns not selected downstream.
    #[case(
        "\
with
  table1 as (
    select
      id,
      name,
      age,
      unused_field1
    from
      source_table1
  ),
  table2 as (
    select
      id,
      email,
      country,
      unused_field2
    from
      source_table2
  ),
  joined_table as (
    select
      table1.id,
      table1.name,
      table1.age,
      table2.email,
      table2.country
    from
      table1
      join table2 on table1.id = table2.id
  )
select
  *
from
  joined_table
",
        vec!["unused_field1", "unused_field2"]
    )]
    // Columns used only in join conditions are used; id is unused.
    #[case(
        "\
with
  table1 as (
    select
      id,
      name,
      age,
      department_id
    from
      source_table1
  ),
  table2 as (
    select
      id,
      email,
      country,
      user_id
    from
      source_table2
  ),
  table3 as (
    select
      department_id,
      department_name
    from
      source_table3
  ),
  joined_table as (
    select
      table1.id,
      table1.name,
      table1.age,
      table2.email,
      table2.country,
      table3.department_name
    from
      table1
      join table2 on table1.id = table2.user_id
      join table3 on table1.department_id = table3.department_id
  )
select
  *
from
  joined_table
",
        vec!["id"]
    )]
    fn test_integration_with_sql_files(#[case] sql: &str, #[case] expected_unused: Vec<&str>) {
        let diagnostics = run_rule(&UnusedColumnInCte, sql);

        assert!(
            !diagnostics.is_empty(),
            "Expected unused columns, but found none"
        );

        let mut found_columns: Vec<String> = diagnostics
            .iter()
            .map(|d| {
                // Extract column name from "Unused column: <name>" message
                d.message()
                    .strip_prefix("Unused column: ")
                    .unwrap_or_else(|| d.message())
                    .to_string()
            })
            .collect();

        found_columns.sort();
        let mut expected_sorted = expected_unused
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>();
        expected_sorted.sort();

        assert_eq!(
            found_columns, expected_sorted,
            "Unused columns mismatch.\nExpected: {:?}\nFound: {:?}",
            expected_sorted, found_columns
        );
    }

    /// Queries that should report no unused columns.
    #[rstest]
    // active_count/inactive_count are used via sum() in the final SELECT.
    #[case(
        "\
with base as (
  select
    user_id,
    case
      when status = 'active' then 1
      else 0
    end as active_count,
    case
      when status = 'inactive' then 1
      else 0
    end as inactive_count
  from
    users
)
select
  user_id,
  sum(active_count) as total_active,
  sum(inactive_count) as total_inactive
from
  base
group by
  user_id
"
    )]
    // Columns used only in JOIN/WHERE conditions are tracked as used.
    #[case(
        "\
with
  source_data as (
    select
      id,
      company_id,
      user_id,
      name
    from
      base_table
  ),
  filtered_data as (
    select
      sd.id,
      sd.name
    from
      source_data as sd
    inner join
      external_table as et
    on
      sd.company_id = et.company_id
      and sd.user_id = et.user_id
  )
select
  *
from
  filtered_data
"
    )]
    #[case(
        "\
with
  table1 as (
    select
      id,
      name
    from
      source
  ),
  table2 as (
    select
      t1.id,
      t1.name
    from
      table1 as t1
  )
select
  *
from
  table2
"
    )]
    // Table aliases with AS keyword used in JOIN conditions.
    #[case(
        "\
with
  orders as (
    select
      order_id,
      customer_id,
      order_date,
      amount
    from
      order_source
  ),
  customers as (
    select
      customer_id,
      customer_name,
      region
    from
      customer_source
  ),
  result as (
    select
      ord.order_id,
      ord.order_date,
      ord.amount,
      cust.customer_name,
      cust.region
    from
      orders as ord
      left join customers as cust on ord.customer_id = cust.customer_id
  )
select
  *
from
  result
"
    )]
    // date_array is used via unnest() in the final SELECT.
    #[case(
        "\
with date_array_cte as (
  select
    user_id,
    generate_date_array(start_date, end_date) as date_array
  from
    users
)
select
  user_id,
  date
from
  date_array_cte,
  unnest(date_array) as date
"
    )]
    // Columns used in PIVOT (aggregate arg and FOR clause) are used.
    #[case(
        "\
with raw_data as (
  select
    category,
    month,
    value
  from
    source_table
),
pivoted as (
  select
    category,
    jan,
    feb,
    mar
  from
    raw_data
  pivot(
    sum(value)
    for month in ('Jan' as jan, 'Feb' as feb, 'Mar' as mar)
  )
)
select * from pivoted
"
    )]
    // SELECT * chained across CTEs tracks all columns as used.
    #[case(
        "\
with
  source_data as (
    select
      id,
      name,
      category,
      created_at
    from
      base_table
  ),
  intermediate as (
    select
      *
    from
      source_data
  ),
  final_data as (
    select
      *
    from
      intermediate
  )
select
  *
from
  final_data
"
    )]
    // select * from a joined table uses all columns from both sides.
    #[case(
        "\
with
  table1 as (
    select
      id,
      name,
      age
    from
      source_table1
  ),
  table2 as (
    select
      id,
      email,
      country
    from
      source_table2
  ),
  joined_table as (
    select
      table1.id,
      table1.name,
      table1.age,
      table2.email,
      table2.country
    from
      table1
      join table2 on table1.id = table2.id
  )
select
  *
from
  joined_table
"
    )]
    fn test_integration_no_unused_columns(#[case] sql: &str) {
        let diagnostics = run_rule(&UnusedColumnInCte, sql);

        assert!(
            diagnostics.is_empty(),
            "Expected no unused columns, but found: {:?}",
            diagnostics
                .iter()
                .map(|diag| diag.message().to_string())
                .collect::<Vec<_>>()
        );
    }

    /// The whole visitor pipeline must detect unused columns on the googlesql
    /// (ZetaSQL) backend, exercising each visitor (CTE extraction, final SELECT
    /// tracing, WHERE, JOIN ON, QUALIFY, PIVOT, UNNEST, SELECT *, aliases, and
    /// cross-CTE dependency tracing). Cases are single statements because the
    /// ZetaSQL parser is one statement at a time.
    #[rstest]
    // Basic: a CTE column selected by neither the final SELECT nor anything else.
    #[case("WITH cte1 AS (SELECT col1, col2, unused FROM t) SELECT col1, col2 FROM cte1", vec!["unused"])]
    // WHERE marks col2 used; col3 stays unused.
    #[case("WITH cte1 AS (SELECT col1, col2, col3 FROM t) SELECT col1 FROM cte1 WHERE col2 > 10", vec!["col3"])]
    // JOIN ON marks the id columns used; `unused` stays unused.
    #[case("WITH cte1 AS (SELECT id, name, unused FROM t1), cte2 AS (SELECT id, value FROM t2) \
            SELECT cte1.name, cte2.value FROM cte1 JOIN cte2 ON cte1.id = cte2.id", vec!["unused"])]
    // QUALIFY marks col1 used (window partition); `unused` stays unused.
    #[case("WITH cte1 AS (SELECT col1, col2, unused FROM t) \
            SELECT col2 FROM cte1 QUALIFY row_number() over (partition by col1) = 1", vec!["unused"])]
    // PIVOT marks value/month used; `unused` stays unused.
    #[case("WITH raw_data AS (SELECT category, month, value, unused FROM t) \
            SELECT category FROM raw_data PIVOT(sum(value) FOR month IN ('Jan' AS jan))", vec!["unused"])]
    // Alias + GROUP BY: unique_id is used; column2 and unused_column are not.
    #[case("WITH cte1 AS (SELECT column1 AS unique_id, column2, unused_column FROM t) \
            SELECT unique_id, count(*) FROM cte1 GROUP BY unique_id", vec!["column2", "unused_column"])]
    // Cross-CTE tracing: final uses d2.k1 (-> d1.k1); d1.orphan and d2.k2 stay unused.
    #[case("WITH d1 AS (SELECT k1, k2, orphan FROM t), d2 AS (SELECT k1, k2 FROM d1) \
            SELECT k1 FROM d2", vec!["k2", "orphan"])]
    // SELECT * in the final query marks every source column used.
    #[case("WITH cte1 AS (SELECT col1, col2 FROM t) SELECT * FROM cte1", vec![])]
    // UNNEST marks arr used; the final SELECT marks other used.
    #[case("WITH cte1 AS (SELECT arr, other FROM t) SELECT other FROM cte1, UNNEST(arr) AS x", vec![])]
    // ORDER BY in the final query marks the ordered column used.
    #[case("WITH c AS (SELECT a, b, unused FROM t) SELECT a FROM c ORDER BY b", vec!["unused"])]
    // ORDER BY with a table qualifier is still a use.
    #[case("WITH c AS (SELECT a, b, unused FROM t) SELECT a FROM c ORDER BY c.b", vec!["unused"])]
    // HAVING references count as uses.
    #[case("WITH c AS (SELECT cat, val, unused FROM t) \
            SELECT cat FROM c GROUP BY cat HAVING sum(val) > 1", vec!["unused"])]
    // JOIN ... USING(col) uses `col` on BOTH sides of the join.
    #[case("WITH c AS (SELECT id, x, unused FROM t), d AS (SELECT id, y FROM t) \
            SELECT c.x, d.y FROM c JOIN d USING (id)", vec!["unused"])]
    // SELECT * EXCEPT(x) still returns every other column, so nothing is unused
    // (the excepted column is mentioned explicitly and treated as a use).
    #[case("WITH c AS (SELECT a, b, x FROM t) SELECT * EXCEPT (x) FROM c", vec![])]
    // SELECT * REPLACE(expr AS col) returns every column and references col.
    #[case("WITH c AS (SELECT a, b FROM t) SELECT * REPLACE (b + 1 AS b) FROM c", vec![])]
    // ORDER BY on a set operation (UNION) has no single owning SELECT, so its
    // columns can't be resolved; the rule must degrade gracefully (no panic, no
    // false positive) and still flag columns unused via the SELECT lists. `un`
    // is never selected anywhere, so it stays unused; `a` is used in both arms.
    #[case("WITH c AS (SELECT a, un FROM t) \
            SELECT a FROM c UNION ALL SELECT a FROM c ORDER BY a", vec!["un"])]
    fn fires_identically_on_the_googlesql_backend(
        #[case] sql: &str,
        #[case] expected_unused: Vec<&str>,
    ) {
        let diagnostics = run_rule(&UnusedColumnInCte, sql);

        let mut found: Vec<String> = diagnostics
            .iter()
            .map(|d| {
                d.message()
                    .strip_prefix("Unused column: ")
                    .unwrap_or_else(|| d.message())
                    .to_string()
            })
            .collect();
        found.sort();

        let mut expected: Vec<String> = expected_unused.iter().map(|s| (*s).to_string()).collect();
        expected.sort();

        assert_eq!(found, expected, "unused columns mismatch for: {sql}");
    }

    fn fixed(sql: &str) -> String {
        let diagnostics = run_rule(&UnusedColumnInCte, sql);
        let fixes: Vec<_> = diagnostics
            .iter()
            .filter_map(|d| d.fix().cloned())
            .collect();
        crate::fix::apply_fixes(sql, &fixes)
    }

    fn unused_count(sql: &str) -> usize {
        run_rule(&UnusedColumnInCte, sql).len()
    }

    #[rstest]
    // first, middle and last item of a multi-line list
    #[case(
        "with c as (\n  select\n    un1,\n    a,\n    un2,\n    b,\n    un3\n  from t\n)\nselect a, b from c\n",
        "with c as (\n  select\n    a,\n    b\n  from t\n)\nselect a, b from c\n"
    )]
    // adjacent unused items
    #[case(
        "with c as (select a, un1, un2, b from t) select a, b from c",
        "with c as (select a, b from t) select a, b from c"
    )]
    #[case(
        "with c as (select a, b, un1, un2 from t) select a, b from c",
        "with c as (select a, b from t) select a, b from c"
    )]
    #[case(
        "with c as (select un1, un2, a from t) select a from c",
        "with c as (select a from t) select a from c"
    )]
    // aliased and qualified items are removed whole
    #[case(
        "with c as (select t.a, t.b as un, t.d from t) select a, d from c",
        "with c as (select t.a, t.d from t) select a, d from c"
    )]
    // a column read by WHERE is not a reason to keep an unused output column
    #[case(
        "with c as (select a, un from t where un > 1) select a from c",
        "with c as (select a from t where un > 1) select a from c"
    )]
    // each CTE is fixed independently
    #[case(
        "with c1 as (select a, un1 from t), c2 as (select a, un2 from c1) select a from c2",
        "with c1 as (select a from t), c2 as (select a from c1) select a from c2"
    )]
    fn removes_unused_items(#[case] sql: &str, #[case] expected: &str) {
        assert_eq!(fixed(sql), expected);
        // fixing again changes nothing
        assert_eq!(fixed(expected), expected);
        assert_eq!(unused_count(expected), 0);
    }

    #[rstest]
    #[case::distinct("with c as (select distinct a, un from t) select a from c")]
    #[case::distinct_all_keyword("with c as (select all a, un from t) select a from c")]
    #[case::group_by_ordinal(
        "with c as (select a, count(*) as un from t group by 1) select a from c"
    )]
    #[case::group_by_all(
        "with c as (select a, un, count(*) as n from t group by all) select n from c"
    )]
    #[case::order_by_ordinal("with c as (select a, un from t order by 1 limit 3) select a from c")]
    #[case::group_by_column(
        "with c as (select a, un, count(*) as n from t group by a, un) select a, n from c"
    )]
    #[case::grouped_unused_column(
        "with c as (select a, g, count(*) as n from t group by a, g) select a, n from c"
    )]
    #[case::order_by_column("with c as (select a, un from t order by un limit 3) select a from c")]
    #[case::order_by_alias(
        "with c as (select a, b as un from t order by un limit 3) select a from c"
    )]
    #[case::order_by_source_of_alias(
        "with c as (select a, b as un from t order by b limit 3) select a from c"
    )]
    #[case::having_alias(
        "with c as (select a, count(*) as un from t group by a having un > 1) select a from c"
    )]
    #[case::window_partition(
        "with c as (select a, un, sum(a) over (partition by un) as s from t) select a, s from c"
    )]
    #[case::window_order(
        "with c as (select a, un, row_number() over (order by un) as rn from t) select a, rn from c"
    )]
    #[case::named_window(
        "with c as (select a, un, sum(a) over w as s from t window w as (partition by un)) select a, s from c"
    )]
    #[case::every_item_unused("with c as (select un1, un2 from t) select 1 from c")]
    #[case::unreferenced_cte("with c as (select un1, un2 from t) select 1")]
    #[case::aggregate_without_group_by(
        "with c as (select count(*) as un, 1 as one from t) select one from c"
    )]
    #[case::aggregate_max_without_group_by(
        "with c as (select max(a) as un, 1 as one from t) select one from c"
    )]
    #[case::block_comment_between_items(
        "with c as (select un, /* the user id */ id from t) select id from c"
    )]
    #[case::line_comment_between_items(
        "with c as (select un, -- the user id\n id from t) select id from c"
    )]
    #[case::whole_row_json("with c as (select x, un from t) select x, to_json_string(c) from c")]
    #[case::whole_row_group_by("with c as (select x, un from t) select x from c group by x, c")]
    #[case::whole_row_where("with c as (select x, un from t) select x from c where c is not null")]
    #[case::whole_row_via_alias(
        "with c as (select x, un from t) select x, to_json_string(q) from c as q"
    )]
    #[case::select_as_struct("with c as (select as struct a, un from t) select 1 from c")]
    #[case::recursive("with recursive c as (select a, un from t) select a from c")]
    #[case::duplicate_cte_name(
        "with c as (select a, un from t) select a from (with c as (select a, un2 from u) select a from c)"
    )]
    fn diagnoses_but_never_rewrites(#[case] sql: &str) {
        assert!(unused_count(sql) > 0, "rule should still flag: {sql}");
        assert_eq!(fixed(sql), sql);
    }

    #[rstest]
    // a consumer CTE that selects `*` makes the source columns' fate ambiguous
    #[case::star_consumer(
        "with a as (select x, un from t), b as (select * from a) select x from b"
    )]
    #[case::star_except_consumer(
        "with a as (select x, un from t), b as (select * except (x) from a) select 1 from b"
    )]
    #[case::derived_table_consumer(
        "with a as (select x, un from t) select q.x from (select x from a) q"
    )]
    #[case::scalar_subquery_consumer(
        "with a as (select x, un from t) select (select max(x) from a) as m"
    )]
    #[case::correlated_subquery(
        "with a as (select x, un from t), b as (select y from u) select y from b where exists (select 1 from a where a.un = b.y)"
    )]
    fn consumer_shape_blocks_the_fix(#[case] sql: &str) {
        assert!(unused_count(sql) > 0, "rule should still flag: {sql}");
        assert_eq!(fixed(sql), sql);
    }

    #[test]
    fn star_expansion_never_edits_the_source_cte() {
        // `b` is `select * from a`; its expanded columns are copies of a's items
        // and must not point at a's text.
        let sql = "with a as (select x, un from t), b as (select * from a) select x from b";
        for d in run_rule(&UnusedColumnInCte, sql) {
            assert!(d.fix().is_none(), "unexpected fix for {d}");
        }
    }

    #[test]
    fn diagnostics_are_unchanged_by_fix_support() {
        let sql = "with c as (\n  select\n    a,\n    un\n  from t\n)\nselect a from c\n";
        let d = run_rule(&UnusedColumnInCte, sql);
        assert_eq!(d.len(), 1);
        assert_eq!((d[0].row(), d[0].col()), (4, 5));
        assert_eq!(d[0].message(), "Unused column: un");
        assert!(d[0].fix().is_some());
    }
}
