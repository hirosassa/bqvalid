-- Comparison with NULL: = / != / <> never evaluate to true
select
  col1
from
  table1
where
  col1 = null
  or null <> col2
