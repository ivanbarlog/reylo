INSERT INTO users (id, name, age) SELECT {id:UInt64}, 'm', materialize(toUInt16(age)) FROM users WHERE id = 1
