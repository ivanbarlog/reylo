create table p (id integer primary key, code int unique);
create table z (id integer unique, code int not null primary key);
create table c (id integer primary key, p_code int references p (code), z_code int references z);
