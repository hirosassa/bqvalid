select
  row_number() over (partition by user_id order by created_at) as rn,
  sum(amount) over (partition by user_id) as total
from
  table1
