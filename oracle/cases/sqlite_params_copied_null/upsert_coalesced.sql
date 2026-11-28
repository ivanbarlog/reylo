insert into w (id, n) values (:id, :n) on conflict (id) do update set nn = coalesce(excluded.n, w.nn)
