insert into books (author_id, title, price, published)
values (:author_id, :title, :price, :published)
returning id
