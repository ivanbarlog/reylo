select lag(y, 1, x) over (order by id) as v from sample
