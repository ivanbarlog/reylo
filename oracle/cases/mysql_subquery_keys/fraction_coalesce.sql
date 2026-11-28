select id from moments where at = coalesce(cast(:v as decimal(20, 6)), 0)
