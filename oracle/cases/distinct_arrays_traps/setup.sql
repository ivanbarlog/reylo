-- What a DISTINCT aggregate keeps distinct that a reader may write alike, which the database's own DISTINCT still makes distinct: a SQL NULL and the document `null`, both `null` inside JSON; a type with a cast of its own to JSON, or a domain over one, which `to_json` writes its values with; a domain over an array, whose values nest; and a row with two fields of one name, two rows that JSON and a read by name each make one object, beside a named type under such an alias, which keeps its type's names. A typed empty array under coalesce is the type both take, whose cast can make two elements one, so that array says nothing. The cast to JSON also writes each item of a JSON array built from its values.
create type mood as enum ('happy', 'sad');
create function mood_json(mood) returns json language sql immutable as $$ select '"same"'::json $$;
create cast (mood as json) with function mood_json(mood);
create domain intarr as int[];
create domain feeling as mood;
create table j (id int primary key, v jsonb, m mood, i int8, n numeric, a intarr);
insert into j values (1, null, 'happy', 9007199254740992, 0.1, '{1,1}'), (2, 'null', 'sad', 9007199254740993, 0.10000000000000001, '{2,2}');
create table moods (id int primary key, f feeling);
insert into moods values (1, 'happy'), (2, 'sad');
create table pairs (x int primary key, y text not null);
insert into pairs values (1, 'same'), (2, 'same');
