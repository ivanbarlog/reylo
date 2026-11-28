select * from (select code from codes except all select code from codes where id < 0) s where s.code = :code
