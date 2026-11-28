create table a (id integer primary key, code int unique);
create table b (id integer primary key, code int);
create table c (id integer primary key, code int references a (code));
