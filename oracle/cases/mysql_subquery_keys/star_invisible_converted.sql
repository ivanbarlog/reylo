select * from (select * from hidden except all select * from shown) s where s.k = :k
