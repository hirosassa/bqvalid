select
  t1.a,
  t2.b
from
  table1 as t1
left join
  table2 as t2
  on t1.id = t2.id
  and t2.status = 'active'
where
  t2.id is null
