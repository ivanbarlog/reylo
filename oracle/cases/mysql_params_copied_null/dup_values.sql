insert into w (id, n) values (:id, :n) on duplicate key update nn = values(n)
