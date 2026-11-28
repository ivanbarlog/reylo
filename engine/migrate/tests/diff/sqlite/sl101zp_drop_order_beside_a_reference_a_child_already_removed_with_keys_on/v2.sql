create table a (id integer primary key, code int);
create table b (id integer primary key, code int);
create table c (id integer primary key, aid int references a (id), yid int not null references y (id) on delete set null);
create table y (id integer primary key, acode int, bcode int, cid int);
