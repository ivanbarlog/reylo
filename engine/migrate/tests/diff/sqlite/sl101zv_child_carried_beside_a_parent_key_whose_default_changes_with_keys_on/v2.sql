create table p (id integer primary key, code text unique);
create table z (id integer primary key, code text unique default 'pending');
create table c (id integer primary key, p_code text, z_code text references z (code));
