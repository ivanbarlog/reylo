select * from (select distinct x from (select id as x from codes union select id from posts) d) u where u.x = :x + 1
