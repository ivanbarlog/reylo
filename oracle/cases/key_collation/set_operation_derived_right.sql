select q.code from (select code from u except all select s.c from (select c from ci_many) s where false) q where q.code = 'a'
