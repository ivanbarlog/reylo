select * from (select id from posts except all select score from scores) s where s.id = :id
