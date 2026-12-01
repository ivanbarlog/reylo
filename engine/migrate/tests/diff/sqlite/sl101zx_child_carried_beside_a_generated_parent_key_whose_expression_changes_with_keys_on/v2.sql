create table p (id integer primary key, code int unique);
create table z (id integer primary key, raw text, code text as (lower(raw)) unique);
create table c (id integer primary key, p_code int references p (code), z_code text references z (code));
