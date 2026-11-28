select s.chosen from (select (row('x', 'a')::plain_pair).* as ignored, u.code from u) as s (first_field, chosen) where s.chosen = 'a'
