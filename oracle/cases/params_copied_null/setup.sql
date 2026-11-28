-- A parameter's NULL lands in every column the statement copies its value into, not only the one
-- it is written to: an upsert's DO UPDATE reads the row the INSERT tried as `excluded`, and a
-- data-modifying WITH query's RETURNING hands what it wrote to the write that reads it, the row an
-- upsert's DO UPDATE writes included. An INSERT that names no columns fills the table's own. A bare
-- parameter takes the refusal of each such column, so each one here copied on into `nn` or `v` is
-- a value. One copied through `coalesce`, kept out by the write's WHERE, or read by an UPDATE's
-- later assignment, which sees the row as it was, may be null. The oracle binds NULL to every
-- parameter typed nullable and fails the case where the database refuses it with a NOT NULL or a
-- CHECK violation.
create table w (id int primary key, n int, nn int not null default 0);
insert into w values (1, 1, 1);
create table wl (v int not null);
-- With no key, an INSERT the WITH query makes goes through whatever the parameters, so the NULL it
-- returns reaches `wl` on every run.
create table wk (n int, nn int not null default 0);
-- A view's column may refuse NULL, by its table or a rule or trigger behind it, but need not: a
-- bare parameter written through one is a value, and one cast to `nullable(…)` may be null there,
-- with no error at the parameter. Postgres takes the NULL through `wv`.
create view wv as select * from w;
