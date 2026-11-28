select * from (select veiled.*, a as k from veiled) d where d.k = :k
