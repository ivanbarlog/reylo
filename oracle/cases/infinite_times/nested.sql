select array[array[time '12:00'], '{NULL}']::time[] as spelled, array[array[time '12:00'], array[time '13:00']]::time[] as nested from moments
