create table a (id integer primary key, code int unique);
create table b (id integer primary key, code int);
create table z (id integer primary key, aid int references a (id));
create table c (id integer primary key, code int references a (code), zid int not null references z (id) on delete set null, bid int);
