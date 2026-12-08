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
# The development commands it checks (migrate dev, db push) refuse to run where CI is set, and the
# cluster is a throwaway one, so CI is unset for the whole run.
unset CI
here="$PWD"
count() { "$reylo" run "$1" | sed -n 4p | tr -d ' '; }
work=""
other=""
kept=""
cleanup() {
  [ -n "$kept" ] && cp "$kept" "$here/reylo/schema.sql" && rm -f "$here"/reylo/migrations/*_reviews*.sql "$here"/reylo/migrations/*_reader*.sql
  rm -f "$here/.reylo.yaml"
  [ -n "$work" ] && rm -rf "$work"
  [ -n "$other" ] && rm -rf "$other"
  return 0
}
trap cleanup EXIT

# Starts from an empty database: what an earlier run left is dropped.
"$reylo" run "drop table if exists books" "drop table if exists authors" "drop table if exists tool_state" "drop table if exists stray" "drop table if exists __reylo_migrations" "drop table if exists __reylo_migrations_lock" "drop role if exists reylo_lab_reader" >/dev/null

echo "== a refused schema changes nothing"
printf 'create table tags (id serial primary key, labels text[]);\n' > /tmp/reylo-dsql-refused.sql
if "$reylo" analyze --sql "select 1" >/dev/null && cp reylo/schema.sql /tmp/reylo-dsql-schema.sql && cat /tmp/reylo-dsql-refused.sql >> reylo/schema.sql && "$reylo" migrate status; then
  cp /tmp/reylo-dsql-schema.sql reylo/schema.sql
  echo "migrate status passed a schema DSQL refuses" >&2
  exit 1
fi
cp /tmp/reylo-dsql-schema.sql reylo/schema.sql

echo "== deploy, with an index built async waited for"
# Deployed with a table another tool keeps left out, so that every check after it compares under the list.
printf 'migrate:\n  exclude:\n    tables: [public.tool_state]\n' > .reylo.yaml
"$reylo" migrate deploy
"$reylo" migrate status

echo "== migrate.exclude leaves out a table another tool keeps, and no other"
"$reylo" run "create table tool_state (id int primary key)" >/dev/null
"$reylo" migrate status | grep -q "Unchanged since its last migration"
"$reylo" run "create table stray (id int primary key)" >/dev/null
if "$reylo" migrate status >/dev/null 2>&1; then echo "migrate status passed a table made outside the migrations" >&2; exit 1; fi
"$reylo" run "drop table stray" "drop table tool_state" >/dev/null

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
  echo "== a grant to a role made outside the migrations replays on shadow clusters"
  "$reylo" run "create role reylo_lab_reader with login" >/dev/null
  printf '\ngrant select on books to reylo_lab_reader;\n' >> reylo/schema.sql
  "$reylo" migrate new reader
  grep -qi "grant select on .*books to reylo_lab_reader" reylo/migrations/*_reader*.sql
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  "$reylo" run "drop table reviews" >/dev/null
fi

rm .reylo.yaml
"$reylo" run "drop table if exists reviews" "drop table books" "drop table authors" "drop table __reylo_migrations" "drop role if exists reylo_lab_reader" >/dev/null
[ "$(count "select count(*) from __reylo_migrations_lock")" = 0 ] || { echo "a run left its hold on the database" >&2; exit 1; }

# A project of its own, on a history of its own: what two deploys at once, a failed index build, and
# a refused push leave.
work="$(mktemp -d)"
mkdir -p "$work/reylo/migrations"
"$reylo" run "drop table if exists counter" "drop table if exists dup" "drop table if exists dups" "drop table if exists one" "drop table if exists two" "drop table if exists three" >/dev/null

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

echo "== two deploys at once from checkouts with different pending migrations: one runs, the other changes nothing"
other="$(mktemp -d)"
mkdir -p "$other/reylo/migrations"
cp reylo/migrations/* "$other/reylo/migrations/"
printf 'create table one (id int primary key);\n' > reylo/migrations/20261129000600_one.sql
printf 'create table two (id int primary key);\n' > "$other/reylo/migrations/20261129000600_two.sql"
"$reylo" migrate deploy > first.log 2>&1 & first=$!
(cd "$other" && "$reylo" migrate deploy) > second.log 2>&1 & second=$!
wait "$first" || true
wait "$second" || true
# The later of the two is refused while the first runs, or finds a migration its files don't have once it's done.
ran="$(count "select count(*) from __reylo_migrations where name in ('20261129000600_one.sql', '20261129000600_two.sql')")"
made="$(count "select count(*) from pg_class where relname in ('one', 'two') and relkind = 'r'")"
[ "$ran" = 1 ] && [ "$made" = 1 ] || { echo "both deploys ran their migrations ($ran recorded, $made tables made)" >&2; cat first.log second.log >&2; exit 1; }
[ "$(count "select count(*) from __reylo_migrations_lock")" = 0 ] || { echo "a deploy left its hold on the database" >&2; cat first.log second.log >&2; exit 1; }
"$reylo" run "drop table if exists one" "drop table if exists two" "delete from __reylo_migrations where name in ('20261129000600_one.sql', '20261129000600_two.sql')" >/dev/null
rm reylo/migrations/20261129000600_one.sql

echo "== a run cut off holds the database until reylo migrate release frees it"
"$reylo" run "insert into __reylo_migrations_lock (id, holder, host, pid) values (1, 'gone', 'a-crashed-runner', 1)" >/dev/null
printf 'create table three (id int primary key);\n' > reylo/migrations/20261129000700_three.sql
if "$reylo" migrate deploy > held.log 2>&1; then echo "a deploy ran beside a run holding the database" >&2; cat held.log >&2; exit 1; fi
grep -q "Another reylo migrate run is using this database" held.log || { cat held.log >&2; exit 1; }
grep -q "on a-crashed-runner (process 1)" held.log || { cat held.log >&2; exit 1; }
[ "$(count "select count(*) from pg_class where relname = 'three'")" = 0 ] || { echo "the refused deploy changed the database" >&2; exit 1; }
"$reylo" migrate release | grep -q "Released this database from the run started at"
"$reylo" migrate release | grep -q "No run is using this database"
"$reylo" migrate deploy
"$reylo" run "drop table three" "delete from __reylo_migrations where name = '20261129000700_three.sql'" >/dev/null
rm reylo/migrations/20261129000700_three.sql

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
"$reylo" run "drop table if exists counter" "drop table if exists dup" "drop table if exists dups" "drop table __reylo_migrations" "drop table if exists __reylo_migrations_lock" >/dev/null
echo "ok"
