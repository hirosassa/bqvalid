# Rules

The list of the linting rules are as follows.

Each rule has a severity: `Error` marks a query that BigQuery would reject at
runtime, and `Warning` marks a performance or maintainability problem that still
runs. The severity is carried in the machine-readable output (see `--format` in
the [README](https://github.com/hirosassa/bqvalid/blob/main/README.md#output-formats)).

The `Rule ID` is the stable identifier used to disable a rule via `--ignore` or
the config file (see
[Ignoring rules](https://github.com/hirosassa/bqvalid/blob/main/README.md#ignoring-rules)).

| Rule | Rule ID | Severity |
| --- | --- | --- |
| Applying a function to a partition column in a filter | `apply_function_to_partition_column` | Warning |
| Comparing `_TABLE_SUFFIX` with subquery | `compare_table_suffix_with_subquery` | Warning |
| Using CURRENT_DATE | `use_current_date` | Warning |
| Contains unused columns in CTE | `unused_column_in_cte` | Warning |
| Unnecessary ORDER BY in CTE or subquery | `unnecessary_order_by` | Warning |
| Invalid GROUP BY usage | `invalid_group_by` | Error |
| Duplicate alias in a SELECT list | `duplicate_alias` | Error |
| Comparing with NULL using `=` / `!=` / `<>` | `null_comparison` | Error |
| `NOT IN` with a subquery | `not_in_with_subquery` | Warning |
| Wildcard table without a `_TABLE_SUFFIX` filter | `wildcard_table_without_suffix_filter` | Warning |
| Using `SELECT *` | `select_star` | Warning |
| Mixing `AND` and `OR` without parentheses | `ambiguous_or_and` | Warning |
| Unused CTE | `unused_cte` | Warning |
| `CROSS JOIN` or comma join without a join condition | `cross_join` | Warning |
| Order-dependent window function without `ORDER BY` | `window_function_without_order` | Warning |
| `WHERE` filter on a `LEFT JOIN`ed table | `where_after_left_join_filter` | Warning |

## Applying a function to a partition column in a filter

Wrapping a partition column in a date/time function or cast inside a `WHERE`
clause prevents BigQuery from pruning partitions, so the query scans the whole
table and bytes billed explode. The query still returns correct results, which
makes this easy to miss in code review — only the bill reveals it.

Because schema information is not available to a static linter, this rule
targets the date/time transforms that are almost always applied to a partition
column: the functions `DATE`, `DATETIME`, `TIMESTAMP`, `TIME`, and their
`*_TRUNC` variants, and casts to `DATE` / `DATETIME` / `TIMESTAMP` / `TIME`.
Non-date functions such as `UPPER(name)` are left alone.

ref: [BigQuery documentation on querying partitioned tables](https://cloud.google.com/bigquery/docs/querying-partitioned-tables#pruning_limiting_partitions)

### Example

```sql
-- The DATE() call keeps BigQuery from pruning partitions: full scan.
select
  *
from
  dataset.table
where
  date(created_at) = '2024-01-01'
```

### Valid use cases

Compare the bare partition column against literals so pruning still applies:

```sql
-- Range on the raw column: only the matching partition is scanned.
select
  *
from
  dataset.table
where
  created_at >= '2024-01-01'
  and created_at < '2024-01-02'
```

## Comparing `_TABLE_SUFFIX` with subquery

Comparing `_TABLE_SUFFIX` pseudo column with dynamic expression like subquery will cause full scan on wildcard tables.

ref: [official code example](https://cloud.google.com/bigquery/docs/querying-wildcard-tables#filter_selected_tables_using_table_suffix)

### Example

```sql
select
  *
from
  dataset.table
where
  _table_suffix between '2022-06-01'
  and (
    select dt from dates
  )

```

## Using CURRENT_DATE

Using `CURRENT_DATE` will make the SQL maintainability worse. Date parameters should be passed by outside of the script.

### Example

```sql
select
  current_date,
  column_a
from
  dataset.table

```

## Contains unused columns in CTE

Unused columns reference in CTE will make the SQL readability worse.

### Example

```sql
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
```

## Unnecessary ORDER BY in CTE or subquery

ORDER BY clauses in CTEs or subqueries have no effect unless they are used with LIMIT/OFFSET or within aggregate functions like ARRAY_AGG. Using ORDER BY without these constructs wastes resources and provides no benefit, as the ordering is not guaranteed to be preserved in the final result.

ref: [BigQuery documentation on query execution](https://cloud.google.com/bigquery/docs/reference/standard-sql/query-syntax#order_by_clause)

### Example

```sql
-- Unnecessary ORDER BY in CTE
WITH sorted_data AS (
  SELECT
    id,
    name
  FROM
    table1
  ORDER BY id  -- This ORDER BY has no effect
)
SELECT
  *
FROM
  sorted_data

-- Unnecessary ORDER BY in subquery
SELECT
  *
FROM (
  SELECT
    id,
    name
  FROM
    table1
  ORDER BY id  -- This ORDER BY has no effect
)
WHERE
  name = 'test'
```

### Valid use cases

ORDER BY is meaningful in the following cases:

```sql
-- Valid: ORDER BY with LIMIT
WITH top_users AS (
  SELECT
    id,
    name
  FROM
    table1
  ORDER BY id
  LIMIT 10  -- ORDER BY is necessary for TOP-N query
)
SELECT * FROM top_users

-- Valid: ORDER BY in ARRAY_AGG
SELECT
  user_id,
  ARRAY_AGG(event_name ORDER BY timestamp) as events  -- ORDER BY controls array order
FROM events
GROUP BY user_id

-- Valid: ORDER BY in final SELECT
SELECT
  id,
  name
FROM
  table1
ORDER BY id  -- ORDER BY in final SELECT controls output order
```

## Invalid GROUP BY usage

When using GROUP BY, all columns in the SELECT clause must either:
1. Appear in the GROUP BY clause, or
2. Be used within an aggregate function

Columns that don't meet either condition will cause a SQL error or produce incorrect results. This rule helps catch these issues early in development.

ref: [BigQuery GROUP BY documentation](https://cloud.google.com/bigquery/docs/reference/standard-sql/query-syntax#group_by_clause)

### Example

```sql
-- Invalid: col2 is not in GROUP BY and not in an aggregate function
SELECT
  col1,
  col2,  -- Error: col2 must be in GROUP BY or aggregated
  COUNT(*) as cnt
FROM
  my_table
GROUP BY col1

-- Invalid: Multiple violations
SELECT
  col1,
  col2,  -- Error: not in GROUP BY
  col3,  -- Error: not in GROUP BY
  COUNT(*) as cnt
FROM
  my_table
GROUP BY col1

-- Invalid: Qualified column name not in GROUP BY
SELECT
  t.col1,
  t.col2,  -- Error: t.col2 must be in GROUP BY or aggregated
  COUNT(*) as cnt
FROM
  my_table t
GROUP BY t.col1
```

### Valid use cases

```sql
-- Valid: All non-aggregated columns are in GROUP BY
SELECT
  col1,
  COUNT(col2) as cnt,
  SUM(col3) as total
FROM
  my_table
GROUP BY col1

-- Valid: Multiple columns in GROUP BY
SELECT
  col1,
  col2,
  MAX(col3) as max_val
FROM
  my_table
GROUP BY col1, col2

-- Valid: All aggregate functions are supported
SELECT
  user_id,
  COUNT(*) as cnt,
  AVG(amount) as avg_amount,
  APPROX_COUNT_DISTINCT(product_id) as unique_products,
  STDDEV(price) as price_stddev
FROM
  sales
GROUP BY user_id

-- Valid: Qualified column names
SELECT
  t1.user_id,
  t2.category,
  COUNT(*) as cnt
FROM
  users t1
JOIN
  orders t2
ON
  t1.id = t2.user_id
GROUP BY t1.user_id, t2.category

-- Valid: Query without GROUP BY
SELECT
  col1,
  col2,
  col3
FROM
  my_table
```

## Duplicate alias in a SELECT list

Giving two columns of the same SELECT list the same alias is ambiguous: BigQuery
rejects the query as soon as the name is referenced from an outer query, a CTE
consumer, or a `GROUP BY` / `ORDER BY`. Because the failure only shows up
downstream, the duplicate is easy to miss when the query is written.

Aliases are compared case-insensitively, as BigQuery does. Columns without an
alias are not compared, so `SELECT t1.id, t2.id` is left alone. Each `SELECT` is
checked on its own, so the same alias in a CTE and in the query that reads it is
fine.

### Example

```sql
-- Invalid: `x` and `X` are the same alias
SELECT
  col1 AS x,
  col2 AS X
FROM
  table1

-- Valid: distinct aliases
SELECT
  col1 AS x,
  col2 AS y
FROM
  table1
```


## Comparing with NULL using `=` / `!=` / `<>`

In SQL, `x = NULL`, `x != NULL` and `x <> NULL` evaluate to NULL for every row,
never to TRUE or FALSE. A `WHERE` or `JOIN ... ON` built on them silently
matches nothing, and the query still runs, so the mistake is easy to miss.

The rule flags these comparisons with `NULL` on either side. The NULL-safe forms
`IS NULL`, `IS NOT NULL` and `IS [NOT] DISTINCT FROM` are left alone.

### Example

```sql
-- Invalid: never true
SELECT col1 FROM table1 WHERE col1 = NULL

-- Valid
SELECT col1 FROM table1 WHERE col1 IS NULL
```


## `NOT IN` with a subquery

`x NOT IN (SELECT ...)` evaluates to NULL, not TRUE, for every row as soon as the
subquery returns a single NULL, so the filter silently matches nothing. It is
also usually executed less efficiently than an anti-join. Use `NOT EXISTS` or
`LEFT JOIN ... WHERE ... IS NULL` instead.

A literal list such as `x NOT IN (1, 2, 3)` and `NOT IN UNNEST(...)` are not
flagged, and neither is the positive `IN (SELECT ...)`.

### Example

```sql
-- Warning
SELECT col1 FROM table1 WHERE col1 NOT IN (SELECT col2 FROM table2)

-- Preferred
SELECT col1 FROM table1 AS t1
WHERE NOT EXISTS (SELECT 1 FROM table2 AS t2 WHERE t2.col2 = t1.col1)
```


## Wildcard table without a `_TABLE_SUFFIX` filter

A wildcard table such as `` `project.dataset.events_*` `` matches every table
sharing the prefix. Unless the `WHERE` clause restricts `_TABLE_SUFFIX`, BigQuery
scans all of them, and the bytes billed grow with every new shard.

The rule flags a wildcard table whose own `SELECT` has no `_TABLE_SUFFIX`
reference in its `WHERE` clause (bare or qualified, e.g. `e._TABLE_SUFFIX`). A
filter in an outer query does not count for a wildcard in a subquery or CTE.
Comparing `_TABLE_SUFFIX` with a subquery is covered separately by
`compare_table_suffix_with_subquery`.

### Example

```sql
-- Warning: scans every events_* table
SELECT col1 FROM `project.dataset.events_*` WHERE col1 = 1

-- Valid
SELECT col1 FROM `project.dataset.events_*`
WHERE _TABLE_SUFFIX BETWEEN '20240101' AND '20240131'
```


## Using `SELECT *`

BigQuery bills by the columns it reads, so `SELECT *` over a wide table inflates
the bytes scanned, and the shape of the result silently changes whenever the
source schema does. List the columns you need.

Both `*` and `t.*` are flagged. These forms are not:

- `* EXCEPT (...)` and `* REPLACE (...)`, where the columns are already curated
- a star inside `EXISTS (...)`, whose columns are never read
- `COUNT(*)`
- a CTE body made only of bare stars (see below)

In this first version a CTE whose body only relays its source with bare stars
(`WITH b AS (SELECT * FROM a)`) is tolerated. A star next to other columns
(`SELECT *, 1 AS n`) and the star of the final query that reads the CTE are still
reported.

### Example

```sql
-- Warning
SELECT * FROM table1

-- Valid
SELECT col1, col2 FROM table1
SELECT * EXCEPT (col3) FROM table1
SELECT COUNT(*) FROM table1
```

## Mixing `AND` and `OR` without parentheses

`AND` binds tighter than `OR`, so `a AND b OR c` means `(a AND b) OR c`. Readers
often assume the opposite, so mixing the two at the same level without
parentheses is flagged. Wrapping the `AND` (or the `OR`) in parentheses makes the
intent explicit and is not flagged.

### Example

```sql
-- Warning
SELECT col1 FROM table1 WHERE col1 = 1 AND col2 = 2 OR col3 = 3

-- Valid
SELECT col1 FROM table1 WHERE (col1 = 1 AND col2 = 2) OR col3 = 3
SELECT col1 FROM table1 WHERE col1 = 1 AND (col2 = 2 OR col3 = 3)
```

## Unused CTE

A CTE that is defined in a `WITH` clause but never referenced is dead code that
readers still have to understand. Remove it.

A reference from another CTE counts as a use, even if that CTE is itself unused
(the outer CTE is reported on its own). A recursive CTE that only refers to
itself is unused. CTE names are compared case-insensitively.

### Example

```sql
-- Warning: `unused` is never referenced
WITH used AS (SELECT col1 FROM table1),
unused AS (SELECT col2 FROM table2)
SELECT col1 FROM used

-- Valid
WITH base AS (SELECT col1 FROM table1),
derived AS (SELECT col1 FROM base)
SELECT col1 FROM derived
```

## `CROSS JOIN` or comma join without a join condition

`CROSS JOIN` and the comma join (`FROM a, b`) pair every row of one side with
every row of the other, so an unintended one multiplies the rows scanned and
returned. Use `JOIN ... ON` instead. A comma join is flagged even when a later
`WHERE` relates the two sides.

Joins against an array of the left-hand row are correlated, not Cartesian, and
are not flagged: `UNNEST(t.arr)` with `,` or `CROSS JOIN`, and a path into a
left-hand alias such as `FROM t, t.arr`.

### Example

```sql
-- Warning
SELECT t1.col1, t2.col2 FROM table1 AS t1 CROSS JOIN table2 AS t2
SELECT t1.col1, t2.col2 FROM table1 AS t1, table2 AS t2

-- Valid
SELECT t1.col1, t2.col2 FROM table1 AS t1 JOIN table2 AS t2 ON t1.id = t2.id
SELECT t1.col1, item FROM table1 AS t1, UNNEST(t1.items) AS item
SELECT t1.col1, item FROM table1 AS t1 CROSS JOIN UNNEST(t1.items) AS item
```

## Order-dependent window function without `ORDER BY`

`ROW_NUMBER`, `RANK`, `DENSE_RANK`, `LAG`, `LEAD`, `FIRST_VALUE`, `LAST_VALUE`,
`NTH_VALUE` and `NTILE` return different results depending on the row order in
the window. Without an `ORDER BY` that order is nondeterministic, so the query
can return different results from run to run.

Aggregate window functions such as `SUM(...) OVER (...)` do not depend on the
order and are not flagged. A window referenced by name (`OVER w`) is resolved
through the `WINDOW` clause of the same `SELECT`; a name that cannot be resolved
is not flagged.

### Example

```sql
-- Warning
SELECT ROW_NUMBER() OVER (PARTITION BY col1) FROM table1

-- Valid
SELECT ROW_NUMBER() OVER (PARTITION BY col1 ORDER BY col2) FROM table1
SELECT SUM(col2) OVER (PARTITION BY col1) FROM table1
```

## `WHERE` filter on a `LEFT JOIN`ed table

A `LEFT JOIN` keeps the left rows that have no match, with `NULL` in the right
table's columns. A `WHERE` condition on a right-table column (`r.status = 'a'`)
is never true for those `NULL`s, so the unmatched rows are dropped and the query
behaves like an `INNER JOIN`. Move the condition to the `ON` clause to keep the
outer join, or write `JOIN` if the inner join is what you mean.

To keep false positives low, this first version only flags a plain
`alias.column <op> literal` comparison (`=`, `!=`, `<>`, `<`, `<=`, `>`, `>=`)
that is one of the top-level `AND` conditions of the `WHERE` clause. `alias` must
be the alias of a `LEFT JOIN`ed table (or its last name segment when it has no
alias); unqualified columns are not resolved. These are not flagged:

- `r.id IS NULL` (the anti-join idiom) and `IS NOT NULL`
- conditions under `OR` or `NOT`, `BETWEEN`, `IN`, `LIKE`
- comparisons against another column, a parameter or `NULL`

### Example

```sql
-- Warning
SELECT t1.col1 FROM table1 AS t1
LEFT JOIN table2 AS t2 ON t1.id = t2.id
WHERE t2.status = 'active'

-- Valid
SELECT t1.col1 FROM table1 AS t1
LEFT JOIN table2 AS t2 ON t1.id = t2.id AND t2.status = 'active'

SELECT t1.col1 FROM table1 AS t1
LEFT JOIN table2 AS t2 ON t1.id = t2.id
WHERE t2.id IS NULL
```
