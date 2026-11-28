create table books (
  id uuid primary key default gen_random_uuid(),
  author_id uuid not null references authors (id),
  title text not null,
  price numeric(10, 2),
  published date
);
