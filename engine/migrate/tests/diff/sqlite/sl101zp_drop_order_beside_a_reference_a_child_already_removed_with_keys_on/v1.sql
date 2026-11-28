create table a (id integer primary key, code int unique);
create table b (id integer primary key, code int unique);
create table c (id integer primary key, aid int references a (id), yid int not null references y (id) on delete set null);
create table y (id integer primary key, acode int references a (code), bcode int references b (code), cid int references c (id));
