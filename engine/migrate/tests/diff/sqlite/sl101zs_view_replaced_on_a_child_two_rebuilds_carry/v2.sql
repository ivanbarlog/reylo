create table p (id integer primary key, a int unique);
create table q (id integer primary key, b int unique);
create table x (id integer primary key, pid integer references p (id), qid integer, v int unique, w int);
create view xv as select id, w from x;
