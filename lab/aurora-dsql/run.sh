#!/usr/bin/env bash
# The live check of Reylo on Amazon Aurora DSQL, on a throwaway cluster DATABASE_URL names by its
# endpoint (postgres://<id>.dsql.<region>.on.aws/postgres), with AWS credentials in the environment
# or AWS_PROFILE. It drops what it makes; never point it at a cluster whose data matters.
set -euo pipefail
cd "$(dirname "$0")"
: "${DATABASE_URL:?set DATABASE_URL to a throwaway Aurora DSQL cluster: postgres://<id>.dsql.<region>.on.aws/postgres}"
reylo="${REYLO_ENGINE_PATH:-../../target/release/reylo}"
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

"$reylo" run "drop table books" "drop table authors" "drop table __reylo_migrations" >/dev/null
echo "ok"
