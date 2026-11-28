insert into w values (:id, :n) on conflict (id) do update set nn = excluded.n
