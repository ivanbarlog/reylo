with a as (insert into wk (n) values (:n) returning n) insert into wl (v) select n from a
