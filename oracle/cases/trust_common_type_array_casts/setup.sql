-- An implicit cast of a user's between two array types, by a function whose array may hold NULL
-- elements: Postgres converts an array whole through it, so the array it returns may be NULL and
-- so may each of its elements.
create type source_value as enum ('a');
create type target_value as enum ('b');
create function to_targets(source_value[]) returns target_value[] language sql immutable as 'select array[null::target_value]';
create cast (source_value[] as target_value[]) with function to_targets(source_value[]) as implicit;
create table sample (id int primary key, x source_value not null, y target_value not null);
insert into sample values (1, 'a', 'b');
