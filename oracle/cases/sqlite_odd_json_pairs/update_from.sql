update t set name = json_object('a', 1, 'b') from (select 1 as x) as s
