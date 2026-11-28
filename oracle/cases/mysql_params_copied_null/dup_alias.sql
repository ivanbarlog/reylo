insert into w (id, n) values (:id, :n) as new on duplicate key update nn = new.n
