select q.code from (select code from u except all select s.chosen from (select p.code, m.c as code from ci_plain p, ci_many m) as s (plain, chosen) where false) q where q.code = 'a'
