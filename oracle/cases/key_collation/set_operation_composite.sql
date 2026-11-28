select q.code from (select u.id, u.code, (row('x', 'y')::plain_pair).* from u except all select (row(1, 'a')::ci_pair).*, p.code, p.code as tail from ci_plain p where false) q where q.code = 'a'
