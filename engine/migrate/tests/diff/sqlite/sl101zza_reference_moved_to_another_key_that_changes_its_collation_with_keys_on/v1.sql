create table p (id integer primary key, code text collate nocase unique, alt text unique);
create table z (id integer primary key, label text);
create table c (id integer primary key, ref text references p (code), z_id integer references z (id));
