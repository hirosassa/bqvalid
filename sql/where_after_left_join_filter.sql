-- the WHERE filter on the right table turns the LEFT JOIN into an INNER JOIN
select
  t1.a,
  t2.b
from
  table1 as t1
left join
  table2 as t2
  on t1.id = t2.id
where
  t2.status = 'active'
