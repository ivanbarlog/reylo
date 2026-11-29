select id from t where json_value(doc, '$."e"'::jsonpath returning ci_text) = 'a'
