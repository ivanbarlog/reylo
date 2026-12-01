create table p (id integer primary key, code int);
create table z (id integer primary key, code int not null);
create table c (id integer primary key, p_code int, z_code int);
