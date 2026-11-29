select t as v from moments left join (select ts as t from moments) s using (t) where moments.t is not null
