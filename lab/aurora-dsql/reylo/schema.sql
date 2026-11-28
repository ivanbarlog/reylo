create table authors (
  id uuid primary key default gen_random_uuid(),
  email text not null,
  profile jsonb,
  joined_at timestamptz not null default now()
);

create unique index async authors_email_key on authors (email);

create table books (
  id uuid primary key default gen_random_uuid(),
  author_id uuid not null references authors (id),
  title text not null,
  price numeric(10, 2),
  published date
);

create index async books_author_idx on books (author_id);
