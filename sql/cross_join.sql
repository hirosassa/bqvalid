-- CROSS JOIN and comma join without a join condition
select
  t1.a,
  t2.b
from
  table1 as t1
cross join
  table2 as t2
