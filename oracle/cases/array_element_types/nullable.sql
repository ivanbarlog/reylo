select array['front'::shelf, null] as with_null, array[null::shelf] as null_only, array[nullif(label, 'back')] as without_back, array[case when id > 0 then label end] as when_only from stock
