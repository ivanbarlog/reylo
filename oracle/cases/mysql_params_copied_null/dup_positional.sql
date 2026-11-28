insert into w values (:id, :n, 0, null) on duplicate key update nn = values(n)
