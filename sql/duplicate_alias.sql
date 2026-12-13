-- Duplicate alias: x is assigned to two columns (the comparison ignores case)
select
  col1 as x,
  col2 as X,
  col3
from
  table1
