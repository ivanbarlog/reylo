select id from receipts where json_value(doc, '$."number"' returning integer) = 7
