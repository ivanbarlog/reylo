create table p (id integer primary key, code int);
create table z (id integer primary key, code any unique) strict;
create table c (id integer primary key, p_code int, z_code integer);
