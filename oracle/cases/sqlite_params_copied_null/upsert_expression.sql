insert into w (id, n) values (:id, :n) on conflict (id) do update set nn = excluded.n + 0
