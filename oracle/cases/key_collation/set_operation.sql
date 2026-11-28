select q.code from (select code from u except all select c from ci_tab where false) q where q.code = 'a'
