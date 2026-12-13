-- unused is defined but never referenced
with used as (
  select
    a
  from
    table1
),

unused as (
  select
    b
  from
    table2
)

select
  a
from
  used
