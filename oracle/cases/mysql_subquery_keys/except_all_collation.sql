select * from (select code from codes except all select label from codes) s where s.code = :code
