-- these tables reference each other, so no order fills them: their keys wait for the commit
pragma defer_foreign_keys = on;
create table new_b (id integer primary key, code int unique);
create table new_c (id integer primary key, aid int references a (id), bid int references new_b (id), yid int references new_y (id));
create table new_y (id integer primary key, code int references a (code), cid int not null references new_c (id) on delete set null, bid int);
insert into new_b (id, code) select id, code from b;
insert into new_c (id, aid, bid, yid) select id, aid, bid, yid from c;
insert into new_y (id, code, cid, bid) select id, code, cid, bid from y;
drop table y;
drop table c;
drop table b;
alter table new_b rename to b;
alter table new_c rename to c;
alter table new_y rename to y;
-- these tables reference each other, so no order fills them: their keys wait for the commit
pragma defer_foreign_keys = on;
create table new_a (id integer primary key, code int);
create table new_y (id integer primary key, code int references new_a (id), cid int not null, bid int references b (code));
create table new_c (id integer primary key, aid int references new_a (id), bid int references b (id), yid int references new_y (id));
insert into new_a (id, code) select id, code from a;
insert into new_y (id, code, cid, bid) select id, code, cid, bid from y;
insert into new_c (id, aid, bid, yid) select id, aid, bid, yid from c;
drop table y;
drop table c;
drop table a;
alter table new_a rename to a;
alter table new_y rename to y;
alter table new_c rename to c;
