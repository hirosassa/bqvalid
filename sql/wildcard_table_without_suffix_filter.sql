-- Wildcard table without a _TABLE_SUFFIX condition scans every matching table
select
  col1
from
  `project.dataset.events_*`
where
  col1 = 1
