create table a (id integer primary key, code int unique);
create table b (id integer primary key, code int);
create table c (id integer primary key, aid int references a (id), bid int references b (id), yid int references y (id));
create table y (id integer primary key, code int references a (code), cid int not null references c (id) on delete set null, bid int);
