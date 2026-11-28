select * from (select id from codes union select id from posts) s where s.id = :id + 1
