-- A user's implicit cast from text to path: a path plus a text is then a sum of two paths, NULL where either is closed, while a sum of numbers or of a path and a point is no sum of paths. The CHECK keeps the text a path, so that the seeded rows leave the sum something to run over.
create cast (text as path) with inout as implicit;
create table shapes (id int primary key, p path not null, t text not null check (t::path is not null), n int not null);
insert into shapes values (1, '((0,0))', '[(1,1)]', 7);
