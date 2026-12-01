create table p (id integer primary key, code text collate nocase unique);
create table z (id integer primary key, raw text, code text as (raw) unique);
create table c (id integer primary key, p_code text references p (code), z_code text);
