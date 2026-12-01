-- A JSON object built from an odd count of arguments, which SQLite prepares and refuses when it
-- runs.
create table t (id integer primary key, name text not null);
-- A view's call, which the statement reading the view runs.
create view v as select json_object('id', id, 'name') as j from t;
