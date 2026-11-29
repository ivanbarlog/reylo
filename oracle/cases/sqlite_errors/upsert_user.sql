insert into users (id, email, age) values (:id, :email, :age) on conflict (id) do update set email = excluded.email
