create table a (id integer primary key, code int);
create table b (id integer primary key, code int unique);
create table z (id integer primary key, aid int references a (id));
create table c (id integer primary key, code int references a (id), zid int not null, bid int references b (code));
