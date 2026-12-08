select array['infinity'::timestamp]::moments as whole, array[at]::moments as moments, array[at]::time[] as times from readings
