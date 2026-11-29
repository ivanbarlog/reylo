-- An implicit cast of a user's between two types of theirs, by a function that may answer NULL:
-- where Postgres converts several values to one common type, the type of one of them, another
-- value converted through such a cast may be NULL however non-null it was.
create type source_value as enum ('a');
create type target_value as enum ('b');
create function to_target(source_value) returns target_value language sql immutable as 'select null::target_value';
create cast (source_value as target_value) with function to_target(source_value) as implicit;
create table sample (id int primary key, x source_value not null, y target_value not null);
insert into sample values (1, 'a', 'b');
-- A cast from text, of another category: Postgres runs it only on the elements of a text array
-- it converts to an array of the enum, every array type being of one category.
create function text_target(text) returns target_value language sql immutable as 'select null::target_value';
create cast (text as target_value) with function text_target(text) as implicit;
-- A cast that is no strict function, which makes a NULL a value.
create type maybe_value as enum ('m');
create function maybe_target(maybe_value) returns target_value language sql immutable as 'select ''b''::target_value';
create cast (maybe_value as target_value) with function maybe_target(maybe_value) as implicit;
create table stored_arrays (id int primary key, v target_value[] not null);
insert into stored_arrays values (1, array[null::target_value]);
