insert into authors (email, profile)
values (:email, :profile)
returning id, email, joined_at
