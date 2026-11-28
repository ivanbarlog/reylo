select q.code from (select code from ci_u except all select code from ci_plain where false) q where q.code = 'a'
