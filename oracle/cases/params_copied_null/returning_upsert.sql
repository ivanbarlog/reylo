with a as (insert into w (id, n) values (1, 0) on conflict (id) do update set n = :n returning n) insert into wl (v) select n from a
