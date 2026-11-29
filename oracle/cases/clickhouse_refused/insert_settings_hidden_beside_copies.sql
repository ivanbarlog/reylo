INSERT INTO things (id, d) WITH (SELECT 1 SETTINGS max_threads = 1) AS w SELECT w + w, {s:String} SETTINGS cast_string_to_dynamic_use_inference = 1, limit = 1000000
