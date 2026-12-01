-- MySQL before 9.2 merges a YEAR with a TINYINT into a TINYINT, which a JSON document holds whole:
-- inside one the merge is typed as the SMALLINT that holds every year.
create table years (id int primary key, y year, ti tinyint);
insert into years values (1, 2026, 5), (2, null, -3);
