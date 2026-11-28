insert into w (id, n) values (:id, :n) on conflict (id) do update set nn = excluded.n where excluded.n is not null
