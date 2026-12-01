create table t1 partition of t (
  g generated always as ((id + 20)) stored
) for values in (1);
