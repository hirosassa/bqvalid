-- Valid: NULL-safe comparisons
select
  col1
from
  table1
where
  col1 is null
  or col2 is not null
  or col3 is distinct from null
