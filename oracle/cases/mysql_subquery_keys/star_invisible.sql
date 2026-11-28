select * from (select * from hidden except all select * from hidden where k < 0) s where s.k = :k
