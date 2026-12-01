create table p (id integer primary key, a int);
create table q (id integer primary key, b int);
create table x (id integer primary key, pid integer references p (id), qid integer references q (id), v int, w int);
create view xv as select id, v from x;
