insert into w (id, n) select :id, :n as v having v is not null on duplicate key update nn = values(n)
