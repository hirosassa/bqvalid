-- Valid: a literal list, NOT EXISTS and an anti-join are not flagged
select
  col1
from
  table1
where
  col1 not in (1, 2, 3)
  and not exists (
    select
      1
    from
      table2
    where
      table2.col2 = table1.col1
  )
