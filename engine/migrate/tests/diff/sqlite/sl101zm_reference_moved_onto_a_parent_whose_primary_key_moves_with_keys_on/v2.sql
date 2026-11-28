create table z (id integer unique, code int not null primary key);
create table b (id integer primary key, code int unique);
create table a (id integer primary key, aid int references z (code), bid int references b (code));
