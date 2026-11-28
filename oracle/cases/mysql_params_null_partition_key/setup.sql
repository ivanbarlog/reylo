-- A table partitioned by LIST or LIST COLUMNS takes a NULL key only where a partition lists NULL,
-- and refuses one otherwise ("Table has no partition for value NULL", 1526). A bare parameter
-- written to such a key is a value. RANGE partitioning puts NULL below every value, and a LIST
-- partition that lists NULL takes it, so there it may be null. The oracle fails a case whose NULL
-- the database refuses with a NOT NULL (1048), a CHECK (3819) or a partitioning (1526) error.
create table lp (k int, v int) partition by list (k) (partition p1 values in (1));
create table lc (k int, v int) partition by list columns (k) (partition p1 values in (1));
create table lpn (k int, v int) partition by list (k) (partition p1 values in (1, null));
create table rp (k int, v int) partition by range (k) (partition p1 values less than maxvalue);
insert into lp values (1, 1);
