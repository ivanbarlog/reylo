INSERT INTO users (id, age) SELECT 94, toUInt16(tupleElement(tuple(1, 300), {i:UInt8}))
