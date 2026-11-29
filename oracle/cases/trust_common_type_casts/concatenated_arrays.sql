select coalesce(array[x] || array[x], array[y] || array[y]) as v from sample
