select id from t where collated_text(json_value(doc, '$."e"' returning ci_text)) = 'a'
