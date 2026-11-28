select * from (select g from shapes union select g from shapes) s where s.g = 0
