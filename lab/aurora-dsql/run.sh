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
here="$PWD"
work=""
kept=""
cleanup() {
  [ -n "$kept" ] && cp "$kept" "$here/reylo/schema.sql" && rm -f "$here"/reylo/migrations/*_reviews*.sql
  [ -n "$work" ] && rm -rf "$work"
  return 0
}
trap cleanup EXIT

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
  kept=/tmp/reylo-dsql-schema.sql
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

# A project of its own, on a history of its own: what two deploys at once, a failed index build, and
# a refused push leave.
work="$(mktemp -d)"
mkdir -p "$work/reylo/migrations"
count() { "$reylo" run "$1" | sed -n 4p | tr -d ' '; }
"$reylo" run "drop table if exists counter" "drop table if exists dup" "drop table if exists dups" >/dev/null

echo "== two deploys at once run a data migration once"
printf 'create table counter (id int primary key, n int not null);\n' > "$work/reylo/migrations/20261129000000_counter.sql"
printf 'insert into counter values (1, 0);\n' > "$work/reylo/migrations/20261129000100_seed.sql"
printf 'update counter set n = n + 1 where id = 1;\n' > "$work/reylo/migrations/20261129000200_bump.sql"
cd "$work"
"$reylo" migrate deploy > first.log 2>&1 & first=$!
"$reylo" migrate deploy > second.log 2>&1 & second=$!
# The second may fail, held back by the migration the first has started: it runs nothing.
wait "$first" || true
wait "$second" || true
"$reylo" migrate deploy || { cat first.log second.log >&2; exit 1; }
[ "$(count "select n from counter")" = 1 ] || { echo "the data migration ran more than once" >&2; cat first.log second.log >&2; exit 1; }

echo "== a unique index whose build fails leaves no index and no history row"
printf 'create table dup (label text);\n' > reylo/migrations/20261129000300_dup.sql
printf "insert into dup values ('a  b'), ('a  b');\n" > reylo/migrations/20261129000400_dup_rows.sql
printf 'create unique index async dup_label on dup (label);\n' > reylo/migrations/20261129000500_dup_label.sql
if "$reylo" migrate deploy; then echo "a unique index over duplicates was built" >&2; exit 1; fi
[ "$(count "select count(*) from pg_class where relname = 'dup_label'")" = 0 ] || { echo "the failed build left its index" >&2; exit 1; }
printf 'create index async dup_label on dup (label);\n' > reylo/migrations/20261129000500_dup_label.sql
"$reylo" migrate deploy

if [ "${1:-}" = "--shadows" ]; then
  echo "== db push waits for an index it adds alone"
  cat reylo/migrations/*_counter.sql reylo/migrations/*_dup.sql reylo/migrations/*_dup_label.sql > reylo/schema.sql
  printf 'create index async counter_n_idx on counter (n);\n' >> reylo/schema.sql
  "$reylo" db push | grep -q "This database matches"
  [ "$(count "select count(*) from pg_index i join pg_class c on c.oid = i.indexrelid where c.relname = 'counter_n_idx' and i.indisvalid")" = 1 ] || { echo "db push left its index unbuilt" >&2; exit 1; }
  echo "== a refused db push renames back the table it renamed"
  sed -e 's/create table dup (label text)/create table dups (label text)/' -e 's/on dup (label)/on dups (label)/' -e 's/create table counter (id int primary key, n int not null)/create table counter (id int primary key)/' -e '/counter_n_idx/d' reylo/schema.sql > schema.next && mv schema.next reylo/schema.sql
  if "$reylo" db push; then echo "db push dropped a column it wasn't told to" >&2; exit 1; fi
  "$reylo" run "select label from dup" >/dev/null
fi
cd "$here"
"$reylo" run "drop table if exists counter" "drop table if exists dup" "drop table if exists dups" "drop table __reylo_migrations" >/dev/null
echo "ok"
