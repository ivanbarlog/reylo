with a as (update w set n = :n where id = :id returning n) insert into wl (v) select n from a where n is not null
