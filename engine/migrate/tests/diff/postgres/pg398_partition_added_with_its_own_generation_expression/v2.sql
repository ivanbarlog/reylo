create table t (id integer not null, g integer generated always as (id + 10) stored) partition by list (id);
create table t1 partition of t (g generated always as (id + 20) stored) for values in (1);
create table t2 partition of t for values in (2);
