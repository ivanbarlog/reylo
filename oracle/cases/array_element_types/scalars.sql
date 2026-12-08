select 'front'::shelf as label, enum_first(null::shelf) as first_label, enum_last(label) as last_label, array[enum_first(null::shelf)] as firsts from stock
