-- A cast to a domain runs the cast to its base type, domains over domains resolved: it is NULL
-- where that cast is, as for a JSON null cast to a number on PostgreSQL 18 and an infinite
-- timestamp cast to a time, and it is a user's cast where the base type's is.
create domain amount as numeric(12, 2);
create domain amount_2 as amount;
create domain since as numeric;
create domain moment as time;
create domain moment_nn as time not null;
create table readings (id int primary key, at timestamp not null, doc jsonb not null, n numeric not null);
insert into readings values (1, '2026-01-01 10:00', '1.5', 1.5), (2, 'infinity', 'null', 2.5);
-- A user's cast function targeting the base type, which the domain's cast then runs.
create function int_label(int4) returns text language sql immutable as 'select null::text';
create cast (int4 as text) with function int_label(int4);
create domain label as text;
-- A domain over an array type is that array: its cast casts each element to the element type,
-- domains resolved, and a domain over the domain is the same array again.
create domain amounts as numeric[];
create domain amounts_2 as amounts;
create domain moments as time[];
create domain labels as text[];
