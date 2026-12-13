-- NOT IN with a subquery matches no rows if the subquery returns a NULL
select
  col1
from
  table1
where
  col1 not in (
    select
      col2
    from
      table2
  )
