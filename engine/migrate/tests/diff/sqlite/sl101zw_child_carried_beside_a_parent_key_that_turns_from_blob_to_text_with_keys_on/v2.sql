create table p (id integer primary key, code int unique);
create table z (id integer primary key, code text unique);
create table c (id integer primary key, p_code int references p (code), z_code integer references z (code));
