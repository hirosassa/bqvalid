select
  t1.a,
  item
from
  table1 as t1
cross join
  unnest(t1.items) as item
