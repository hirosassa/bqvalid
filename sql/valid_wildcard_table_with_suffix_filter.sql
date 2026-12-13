-- Valid: the wildcard table is limited by a _TABLE_SUFFIX condition
select
  col1
from
  `project.dataset.events_*`
where
  _table_suffix between '20240101' and '20240131'
