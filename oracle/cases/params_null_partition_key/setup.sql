-- A partitioned table routes each row it is written by its partition key, and a NULL key that no
-- partition takes is refused ("no partition of relation … found for row", 23514): LIST with no
-- partition that lists NULL and no DEFAULT partition, and RANGE with no DEFAULT partition. A bare
-- parameter written to such a key is a value. A LIST partition that lists NULL, a DEFAULT
-- partition, and HASH partitioning each take the NULL, so there it may be null. The oracle binds
-- NULL to every parameter typed nullable and fails the case where the database refuses it.
create table lp (k int, v int) partition by list (k);
create table lp1 partition of lp for values in (1);
create table lpn (k int, v int) partition by list (k);
create table lpn1 partition of lpn for values in (1, null);
create table lpd (k int, v int) partition by list (k);
create table lpd1 partition of lpd for values in (1);
create table lpd_rest partition of lpd default;
create table rp (k int, v int) partition by range (k);
create table rp1 partition of rp for values from (minvalue) to (maxvalue);
create table hp (k int, v int) partition by hash (k);
create table hp0 partition of hp for values with (modulus 1, remainder 0);
insert into lp values (1, 1);
-- A bound is read as SQL values: a string that holds the text NULL is no NULL.
create table lt (k text, v int) partition by list (k);
create table lt1 partition of lt for values in ('a', 'x(NULL)', 'y, NULL)');
