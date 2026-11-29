#!/usr/bin/env bash
# The live check of Reylo on Amazon Aurora DSQL, on a throwaway cluster DATABASE_URL names by its
# endpoint (postgres://<id>.dsql.<region>.on.aws/postgres), with AWS credentials in the environment
# or AWS_PROFILE. It drops what it makes; never point it at a cluster whose data matters.
set -euo pipefail
cd "$(dirname "$0")"
: "${DATABASE_URL:?set DATABASE_URL to a throwaway Aurora DSQL cluster: postgres://<id>.dsql.<region>.on.aws/postgres}"
reylo="${REYLO_ENGINE_PATH:-../../target/release/reylo}"
reylo="$(cd "$(dirname "$reylo")" && pwd)/$(basename "$reylo")"
case "$DATABASE_URL" in *.dsql.*.on.aws*) ;; *) echo "DATABASE_URL names no Aurora DSQL endpoint" >&2; exit 2 ;; esac

# Starts from an empty database: what an earlier run left is dropped.
"$reylo" run "drop table if exists books" "drop table if exists authors" "drop table if exists __reylo_migrations" >/dev/null

echo "== a refused schema changes nothing"
printf 'create table tags (id serial primary key, labels text[]);\n' > /tmp/reylo-dsql-refused.sql
if "$reylo" analyze --sql "select 1" >/dev/null && cp reylo/schema.sql /tmp/reylo-dsql-schema.sql && cat /tmp/reylo-dsql-refused.sql >> reylo/schema.sql && "$reylo" migrate status; then
  cp /tmp/reylo-dsql-schema.sql reylo/schema.sql
  echo "migrate status passed a schema DSQL refuses" >&2
  exit 1
fi
cp /tmp/reylo-dsql-schema.sql reylo/schema.sql

echo "== deploy, with an index built async waited for"
"$reylo" migrate deploy
"$reylo" migrate status

echo "== the type check and .run() over pg with an IAM token"
nub run typecheck
nub run check

echo "== a second deploy is up to date"
"$reylo" migrate deploy | grep -q "Up to date"

if [ "${1:-}" = "--shadows" ]; then
  # The commands that make shadow clusters: each makes and deletes two or three, a minute or more.
  echo "== migrate new, with a new table and a column added with a default, on shadow clusters"
  cp reylo/schema.sql /tmp/reylo-dsql-schema.sql
  trap 'cp /tmp/reylo-dsql-schema.sql reylo/schema.sql; rm -f reylo/migrations/*_reviews*.sql' EXIT
  sed -i.bak 's/  joined_at timestamptz not null default now()/  joined_at timestamptz not null default now(),\n  verified boolean default false/' reylo/schema.sql && rm -f reylo/schema.sql.bak
  printf '\ncreate table reviews (\n  id uuid primary key default gen_random_uuid(),\n  book_id uuid not null references books (id),\n  stars int not null check (stars between 1 and 5)\n);\n\ncreate index async reviews_book_idx on reviews (book_id);\n' >> reylo/schema.sql
  "$reylo" migrate new reviews
  grep -q "create index async reviews_book_idx" reylo/migrations/*_reviews*.sql
  grep -q "references books(id)" reylo/migrations/*_reviews*.sql
  echo "== migrate dev applies them"
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  echo "== db introspect writes SQL DSQL runs"
  "$reylo" db introspect | grep -q "create index async reviews_book_idx"
  "$reylo" run "drop table reviews" >/dev/null
fi

"$reylo" run "drop table if exists reviews" "drop table books" "drop table authors" "drop table __reylo_migrations" >/dev/null

# A project of its own, in a directory of its own, on the same cluster once the lab's tables are gone.
project=$(mktemp -d)
mkdir -p "$project/reylo/migrations"
cd "$project"
"$reylo" run "drop table if exists hits" "drop table if exists dup" "drop table if exists __reylo_migrations" >/dev/null

echo "== two deploys at once run a migration once"
printf 'create table hits (id uuid primary key default gen_random_uuid());\n' > reylo/migrations/20261129000000_hits.sql
printf 'insert into hits default values;\n' > reylo/migrations/20261129000100_hit.sql
"$reylo" migrate deploy > first.log 2>&1 &
"$reylo" migrate deploy > second.log 2>&1 &
wait || true
# Whatever the loser left pending, a deploy on its own finishes.
"$reylo" migrate deploy >/dev/null
# Divides by zero, and fails, unless the insert ran exactly once.
"$reylo" run "select 1 / (case when count(*) = 1 then 1 else 0 end) from hits" >/dev/null

echo "== a unique index whose build fails leaves nothing, and runs again once its rows are fixed"
printf 'create table dup (id int primary key, v int not null);\n' > reylo/migrations/20261129000200_dup.sql
printf 'insert into dup values (1, 1), (2, 1);\n' > reylo/migrations/20261129000300_dup_rows.sql
printf 'create unique index async dup_v_key on dup (v);\n' > reylo/migrations/20261129000400_dup_v_key.sql
if "$reylo" migrate deploy > failed.log 2>&1; then
  echo "a unique index over duplicates was built" >&2
  exit 1
fi
"$reylo" run "delete from dup where id = 2" >/dev/null
"$reylo" migrate deploy

"$reylo" run "drop table hits" "drop table dup" "drop table __reylo_migrations" >/dev/null
cd - >/dev/null
rm -rf "$project"
echo "ok"
