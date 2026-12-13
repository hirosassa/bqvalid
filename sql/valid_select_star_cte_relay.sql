-- Valid: CTEs that only relay their source with a bare star are tolerated
with a as (
  select
    *
  from
    table1
),
b as (
  select
    *
  from
    a
)
select
  col1
from
  b
