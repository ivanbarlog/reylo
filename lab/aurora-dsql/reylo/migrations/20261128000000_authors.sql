create table authors (
  id uuid primary key default gen_random_uuid(),
  email text not null,
  profile jsonb,
  joined_at timestamptz not null default now()
);
