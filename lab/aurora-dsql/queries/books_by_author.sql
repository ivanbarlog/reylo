select b.title, b.price, b.published, a.email, a.profile
from books b
join authors a on a.id = b.author_id
where a.email = :email
order by b.title
