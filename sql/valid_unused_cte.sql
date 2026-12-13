with base as (
  select
    a
  from
    table1
),

derived as (
  select
    a
  from
    base
)

select
  a
from
  derived
