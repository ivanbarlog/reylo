select array['null'::jsonb]::_numeric as numbers, array['infinity'::timestamp]::_time as times, array[doc]::_numeric as docs, array[at]::_time as moments, array[n]::_numeric as kept from readings
