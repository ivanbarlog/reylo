create table a (id integer unique, code int not null, primary key (id, code));
create table b (id integer primary key, code int unique);
create table c (id integer primary key, code int references b (code));
