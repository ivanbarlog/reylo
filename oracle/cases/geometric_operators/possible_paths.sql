select coalesce(pa, '((0,0))') + pa as coalesced, case when n > 0 then pa else pa end + pa as branches, pg::path + pa as cast, (pa + pt) + pa as nested from shapes
