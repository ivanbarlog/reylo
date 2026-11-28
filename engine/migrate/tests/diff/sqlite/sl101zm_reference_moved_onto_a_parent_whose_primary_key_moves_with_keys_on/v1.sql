create table z (id integer primary key, code int not null);
create table b (id integer primary key, code int);
create table a (id integer primary key, aid int references z, bid int);
