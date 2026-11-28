select q.code from (select code from u intersect all select c from ci_many) q where q.code = 'a'
