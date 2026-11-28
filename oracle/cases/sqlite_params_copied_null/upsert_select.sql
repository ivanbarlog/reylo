insert into w (id, n) select :id, :n where true on conflict (id) do update set nn = excluded.n
