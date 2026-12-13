-- Valid: EXCEPT / REPLACE, EXISTS and COUNT(*) are not flagged
select
  * except (col2),
  count(*) over () as total
from
  table1
where
  exists (
    select
      *
    from
      table2
    where
      table2.col1 = table1.col1
  )
