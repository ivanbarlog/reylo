insert into w (id, n) select :id, :n on duplicate key update nn = values(n)
