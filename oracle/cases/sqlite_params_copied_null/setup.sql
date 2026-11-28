-- A parameter's NULL lands in every column the statement copies its value into, not only the one
-- it is written to: an upsert's DO UPDATE reads the row the INSERT tried as `excluded`. A bare
-- parameter takes the refusal of each such column, so each one here copied on into `nn` is a
-- value. One copied through `coalesce`, kept out by the DO UPDATE's WHERE or by the WHERE of the SELECT that feeds
-- the INSERT, or read by an UPDATE's
-- later assignment, which sees the row as it was, may be null. The oracle fails a case whose NULL
-- the database refuses.
create table w (id integer primary key, n int, nn int not null default 0);
insert into w values (1, 1, 1);
