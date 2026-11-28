select jsonb_agg(distinct p) as docs, array_agg(distinct p) as rows from pairs p(a, a)
