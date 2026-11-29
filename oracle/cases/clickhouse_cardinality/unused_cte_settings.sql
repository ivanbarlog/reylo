WITH c AS (SELECT id FROM users SETTINGS max_threads = 1) SELECT 1 AS n
