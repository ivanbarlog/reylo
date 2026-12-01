-- An infinite timestamp has no time of day: its cast to time or timetz is NULL, while a cast from text, a literal or the clock is never NULL.
create table moments (id int primary key, at timestamp not null, tz timestamptz not null, label text not null check (label::time is not null), ats timestamp[] not null);
insert into moments values (1, 'infinity', '-infinity', '12:00', '{infinity}');
