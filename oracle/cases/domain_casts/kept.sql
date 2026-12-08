select array[n::amount] as amounts, array[n::amount_2] as nested, array[n::numeric::amount] as cast_first, array[n] as numbers, array[null::amount] as null_only from readings
