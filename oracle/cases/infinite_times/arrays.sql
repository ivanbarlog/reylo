select array[at, now()]::time[] as mixed, array[time '12:00']::time[] as kept, array['12:00']::time[] as literals, array[now()]::timetz[] as clocks, array[label]::time[] as texts from moments
