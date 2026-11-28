select jsonb_agg(distinct o) as nested from (select q as r from (values (1, 'same'), (2, 'same')) as q(x, x)) o
