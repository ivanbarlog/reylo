insert into w (id, n) select :id, :n as v where v is not null on conflict (id) do update set nn = excluded.n
