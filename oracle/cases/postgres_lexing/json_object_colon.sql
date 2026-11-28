select json_object('x':true) as a, json_object('k' /* c */ :fin) as b, json_object(lower('K'):fin) as c, json_object(id::text:fin) as d, json_object('n' value :n::int) as e from t
