create table p (id integer primary key, code text unique, alt text collate nocase unique);
create table z (id integer primary key, label text default 'held');
create table c (id integer primary key, ref text references p (alt), z_id integer references z (id));
