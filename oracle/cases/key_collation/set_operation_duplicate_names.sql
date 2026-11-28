select q.code from (select upper(code) as k, code from u except all select p.code, m.c as code from ci_plain p, ci_many m where false) q where q.code = 'a'
