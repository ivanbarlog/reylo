select * from (select id from posts intersect all select cast(id as double) from posts) s where s.id = :id
