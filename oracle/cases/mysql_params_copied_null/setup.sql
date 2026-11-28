-- A parameter's NULL lands in every column the statement copies its value into, not only the one
-- it is written to. MySQL reads a column, where a value is written, as what the statement wrote to
-- it before: in a VALUES row or an INSERT's SET, the columns set earlier in the list; in a
-- single-table UPDATE's SET and an ON DUPLICATE KEY UPDATE's, the assignments before it, left to
-- right; and `VALUES(c)` or the row alias's `new.c`, the row the INSERT tried. A multiple-table
-- UPDATE carries out its assignments in no order MySQL promises. A bare parameter takes the
-- refusal of each such column, so each one here copied on into `nn` is a value. One copied through
-- `coalesce`, read before it is written, or kept out by the HAVING of
-- the SELECT that feeds the INSERT, may be null. An INSERT that names no columns fills the table's
-- own. The oracle fails a case whose NULL the
-- database refuses with a NOT NULL (1048) or a CHECK (3819) error.
create table w (id int primary key, n int, nn int not null default 0, m int);
insert into w values (1, 1, 1, 1);
create table w2 (id int primary key, nn int not null);
insert into w2 values (1, 1);
-- A view's column may refuse NULL, by its table or a trigger behind it, but need not: a bare
-- parameter written through one is a value, and one cast to `nullable(…)` may be null there, with
-- no error at the parameter. MySQL takes the NULL through `wv`.
create view wv as select * from w;
