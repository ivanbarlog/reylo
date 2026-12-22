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
  [ -n "$kept" ] && cp "$kept" "$here/reylo/schema.sql" && rm -f "$here"/reylo/migrations/*_reviews*.sql "$here"/reylo/migrations/*_reader*.sql "$here"/reylo/migrations/*_tickets*.sql
  rm -f "$here/.reylo.yaml"
  [ -n "$work" ] && rm -rf "$work"
  [ -n "$other" ] && rm -rf "$other"
  return 0
}
trap cleanup EXIT

# Starts from an empty database: what an earlier run left is dropped.
"$reylo" run "drop table if exists books" "drop table if exists authors" "drop table if exists tool_state" "drop table if exists stray" "drop table if exists tickets" "drop function if exists tickets_label()" "drop function if exists doubled(int)" "drop sequence if exists ticket_no" "drop sequence if exists countdown" "drop table if exists counters" "drop table if exists __reylo_migrations" "drop table if exists __reylo_migrations_lock" "drop role if exists reylo_lab_reader" >/dev/null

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
  sed -i.bak 's/  email text not null,/  email text not null,\n  constraint email_present check (length(email) > 0),/' reylo/schema.sql && rm -f reylo/schema.sql.bak
  "$reylo" migrate new reviews
  grep -qi "add constraint email_present check .*not valid" reylo/migrations/*_reviews*.sql
  grep -qi "alter table async .*authors validate constraint email_present" reylo/migrations/*_reviews*.sql
  grep -q "create index async reviews_book_idx" reylo/migrations/*_reviews*.sql
  grep -q "references books(id)" reylo/migrations/*_reviews*.sql
  echo "== migrate dev applies them"
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  [ "$(count "select count(*) from pg_constraint where conname = 'email_present' and convalidated")" = 1 ] || { echo "the new check was not validated" >&2; exit 1; }
  echo "== db introspect writes SQL DSQL runs"
  "$reylo" db introspect | grep -q "create index async reviews_book_idx"
  echo "== a grant to a role made outside the migrations replays on shadow clusters"
  "$reylo" run "create role reylo_lab_reader with login" >/dev/null
  printf '\ngrant select on books to reylo_lab_reader;\n' >> reylo/schema.sql
  "$reylo" migrate new reader
  grep -qi "grant select on .*books to reylo_lab_reader" reylo/migrations/*_reader*.sql
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  echo "== a sequence's and an identity's options change, its start moved past the rows"
  printf '\ncreate sequence ticket_no cache 1;\n\ncreate table tickets (\n  id bigint generated by default as identity (cache 1) primary key,\n  label text\n);\n' >> reylo/schema.sql
  # A trigger goes through the same rounds: made with its function, changed, switched off, dropped.
  printf '\ncreate function tickets_label() returns trigger language plpgsql as $$ begin new.label := upper(new.label); return new; end $$;\n\ncreate trigger tickets_label before insert on tickets for each row execute function tickets_label();\n' >> reylo/schema.sql
  "$reylo" migrate new tickets
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  "$reylo" run "insert into tickets (label) values ('a'), ('b'), ('c')" "select nextval('ticket_no')" "select nextval('ticket_no')" >/dev/null
  [ "$(count "select count(*) from tickets where label in ('A', 'B', 'C')")" = 3 ] || { echo "the trigger didn't fire" >&2; exit 1; }
  sed -i.bak -e 's/create sequence ticket_no cache 1;/create sequence ticket_no cache 65536 start 100 increment 5 minvalue 10 maxvalue 100000;/' \
    -e 's/generated by default as identity (cache 1) primary key/generated by default as identity (cache 1 start with 500 increment by 2 maxvalue 1000000) primary key/' \
    -e 's/create trigger tickets_label before insert on/create trigger tickets_label before insert or update of label on/' reylo/schema.sql && rm -f reylo/schema.sql.bak
  "$reylo" migrate new tickets_moved
  cat reylo/migrations/*_tickets_moved*.sql
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  [ "$(count "select nextval('ticket_no')")" -ge 100 ] || { echo "the sequence's start didn't move" >&2; exit 1; }
  "$reylo" run "insert into tickets (label) values ('d')" >/dev/null
  [ "$(count "select max(id) from tickets")" -ge 500 ] || { echo "the identity's start didn't move" >&2; exit 1; }
  "$reylo" run "update tickets set label = 'changed' where label = 'D'" >/dev/null
  [ "$(count "select count(*) from tickets where label = 'CHANGED'")" = 1 ] || { echo "the changed trigger didn't fire on an update" >&2; exit 1; }
  echo "== cycle on, an identity's minvalue closing in past where it stands, and a descending sequence"
  sed -i.bak -e 's/maxvalue 100000;/maxvalue 100000 cycle;/' \
    -e 's/identity (cache 1 start with 500 increment by 2 maxvalue 1000000)/identity (cache 1 start with 2000 increment by 2 minvalue 2000 maxvalue 1000000)/' reylo/schema.sql && rm -f reylo/schema.sql.bak
  printf '\ncreate sequence countdown as bigint increment by -1 cache 1;\n\nalter table tickets disable trigger tickets_label;\n' >> reylo/schema.sql
  "$reylo" migrate new tickets_more
  cat reylo/migrations/*_tickets_more*.sql
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  "$reylo" run "insert into tickets (label) values ('e')" >/dev/null
  [ "$(count "select max(id) from tickets")" -ge 2000 ] || { echo "the identity's minvalue didn't move it" >&2; exit 1; }
  [ "$(count "select count(*) from tickets where label = 'e'")" = 1 ] || { echo "the trigger fired while off" >&2; exit 1; }
  [ "$(count "select nextval('countdown')")" = -1 ] || { echo "the descending sequence didn't start at -1" >&2; exit 1; }
  echo "== a restart from bounds that share no value, cycle off, and a descending sequence altered"
  sed -i.bak -e 's/create sequence ticket_no cache 65536 start 100 increment 5 minvalue 10 maxvalue 100000 cycle;/create sequence ticket_no cache 65536 start 200000 increment 5 minvalue 200000 maxvalue 300000 no cycle;/' \
    -e 's/create sequence countdown as bigint increment by -1 cache 1;/create sequence countdown as bigint increment by -3 start with -50 minvalue -1000 maxvalue -10 cache 1;/' \
    -e '/tickets_label/d' reylo/schema.sql && rm -f reylo/schema.sql.bak
  "$reylo" migrate new tickets_last
  cat reylo/migrations/*_tickets_last*.sql
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  [ "$(count "select nextval('ticket_no')")" -ge 200000 ] || { echo "the sequence didn't restart in its new bounds" >&2; exit 1; }
  [ "$(count "select nextval('countdown')")" -le -50 ] || { echo "the descending sequence didn't move to its start" >&2; exit 1; }
  [ "$(count "select count(*) from pg_proc where proname = 'tickets_label'")" = 0 ] || { echo "the trigger's function wasn't dropped" >&2; exit 1; }
  echo "== an identity made always, restarted in bounds that share no value, and cycling, and a sequence owned by a column"
  sed -i.bak -e 's/generated by default as identity (cache 1 start with 2000 increment by 2 minvalue 2000 maxvalue 1000000)/generated always as identity (cache 1 start with 5000000 increment by 2 minvalue 5000000 maxvalue 6000000 cycle)/' reylo/schema.sql && rm -f reylo/schema.sql.bak
  printf '\nalter sequence ticket_no owned by tickets.id;\n' >> reylo/schema.sql
  "$reylo" migrate new tickets_final
  cat reylo/migrations/*_tickets_final*.sql
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  "$reylo" run "insert into tickets (label) values ('f')" >/dev/null
  [ "$(count "select max(id) from tickets")" -ge 5000000 ] || { echo "the identity didn't restart in its new bounds" >&2; exit 1; }
  echo "== an identity added to a column that exists, then dropped"
  # An SQL function beside it, whose body the plan leaves unchecked as it makes it.
  printf '\ncreate table counters (\n  id bigint primary key,\n  n bigint\n);\n\ncreate function doubled(n int) returns int language sql immutable as $$ select n * 2 $$;\n' >> reylo/schema.sql
  "$reylo" migrate new tickets_counters
  "$reylo" migrate dev
  sed -i.bak -e 's/^  id bigint primary key,$/  id bigint generated by default as identity (cache 1) primary key,/' reylo/schema.sql && rm -f reylo/schema.sql.bak
  "$reylo" migrate new tickets_counters_identity
  cat reylo/migrations/*_tickets_counters_identity*.sql
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  "$reylo" run "insert into counters (n) values (1)" >/dev/null
  [ "$(count "select count(*) from counters where id is not null")" = 1 ] || { echo "the identity added to counters.id gave no value" >&2; exit 1; }
  sed -i.bak -e 's/^  id bigint generated by default as identity (cache 1) primary key,$/  id bigint primary key,/' reylo/schema.sql && rm -f reylo/schema.sql.bak
  "$reylo" migrate new tickets_counters_plain
  cat reylo/migrations/*_tickets_counters_plain*.sql
  "$reylo" migrate dev
  "$reylo" migrate status | grep -q "Unchanged since its last migration"
  "$reylo" run "drop table tickets" "drop table counters" "drop function doubled(int)" "drop sequence if exists ticket_no" "drop sequence countdown" >/dev/null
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

echo "== failed validation keeps the check and permits a retry after the data is fixed"
add_check=20261129000800_counter_min.sql
validate=20261129000900_validate.sql
printf 'alter table counter add constraint counter_min check (n >= 2) not valid;\n' > "reylo/migrations/$add_check"
printf 'alter table async counter validate constraint counter_min;\n' > "reylo/migrations/$validate"
if "$reylo" migrate deploy > validate.log 2>&1; then echo "validation accepted an existing violation" >&2; exit 1; fi
grep -q "remains NOT VALID" validate.log || { cat validate.log >&2; exit 1; }
[ "$(count "select count(*) from pg_constraint where conname = 'counter_min' and not convalidated")" = 1 ] || { echo "failed validation lost the check" >&2; exit 1; }
[ "$(count "select count(*) from __reylo_migrations where name = '$validate'")" = 0 ] || { echo "failed validation left a history row" >&2; exit 1; }
"$reylo" run "update counter set n = 2" >/dev/null
"$reylo" migrate deploy
[ "$(count "select count(*) from pg_constraint where conname = 'counter_min' and convalidated")" = 1 ] || { echo "validation did not finish" >&2; exit 1; }

# Keep db push last: it changes the schema outside migration history, so deploy would refuse it.
if [ "${1:-}" = "--shadows" ]; then
  # A shadow replays the migrations without the row repair, so remove the validation fixture too.
  "$reylo" run "alter table counter drop constraint counter_min" "delete from __reylo_migrations where name in ('$add_check', '$validate')" >/dev/null
  rm "reylo/migrations/$add_check" "reylo/migrations/$validate"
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
