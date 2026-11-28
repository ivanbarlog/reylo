select l.v from sample, lateral (values (x), (y)) as l (v)
