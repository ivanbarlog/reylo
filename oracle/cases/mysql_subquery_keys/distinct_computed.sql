select * from (select distinct x from (select id + 0 as x from posts) d) u where u.x = :x + 1
