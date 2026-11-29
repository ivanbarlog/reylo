-- An implicit cast of a user's between two built-in types no built-in cast converts, by a function
-- that may answer NULL: a value Postgres converts to the other's type through it may be NULL.
create function time_stamp(time) returns timestamp language sql immutable as 'select null::timestamp';
create cast (time as timestamp) with function time_stamp(time) as implicit;
create table moments (id int primary key, t time not null, ts timestamp not null);
insert into moments values (1, '12:00', '2026-01-01 00:00');
