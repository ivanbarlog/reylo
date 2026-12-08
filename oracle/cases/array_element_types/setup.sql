-- An array's elements are of its element type, whatever that type is: an enum, a domain, a range,
-- a composite, or a built-in the text reads with the type's input function.
create type shelf as enum ('front', 'back', 'clearance');
create domain amount as numeric(12, 2);
create type postal as (city text, zip text);
create table stock (id int primary key, label shelf not null, price amount not null, span int4range not null, spans int4multirange not null, place postal not null, addr inet not null, maybe_label shelf);
insert into stock values (1, 'front', 1.50, '[1,3)', '{[1,3)}', ('oslo', '0001'), '10.0.0.1', 'back'), (2, 'back', 2.00, '[5,7)', '{[5,7)}', ('bergen', '5003'), '10.0.0.2', null);
