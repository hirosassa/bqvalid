-- Valid: every alias is distinct and columns without an alias are not compared
select
  t1.id,
  t2.id,
  t1.col1 as x,
  t2.col1 as y
from
  table1 as t1
join
  table2 as t2
on
  t1.id = t2.id
