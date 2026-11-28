select * from (select id from posts except all select 0e0) s where s.id = :id
