-- ROW_NUMBER depends on row order but the window has no ORDER BY
select
  row_number() over (partition by user_id) as rn
from
  table1
