select * from (select posts.* from posts except all select posts.* from posts where id < 0) s where s.id = :id
