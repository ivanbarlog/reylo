update w set n = :n, nn = coalesce(n, 0) where id = :id
