# Aurora DSQL

A live check of Reylo on Amazon Aurora DSQL: `reylo migrate deploy` and `status` on a cluster, an index built `async` waited for, a schema DSQL refuses refused before any change, the queries in `queries/` typed against the cluster and run with `pg`, whose password is a fresh IAM token for each connection, two deploys at once running a migration once, a failed unique index build leaving nothing behind, and a failed constraint validation retried after correcting the rows.

It needs a cluster, so it runs by hand, or in `.github/workflows/aurora-dsql.yml` when a maintainer dispatches it, never on a pull request. Each week that workflow runs `nub run capabilities` alone.

```sh
cargo build --release -p reylo-cli    # at the repository root
cd lab/aurora-dsql && nub install
ln -sfn ../../.. node_modules/reylo   # nub install removes the link
aws dsql create-cluster --no-deletion-protection-enabled --tags purpose=reylo-dsql
export DATABASE_URL=postgres://<id>.dsql.<region>.on.aws/postgres AWS_PROFILE=<profile>
./run.sh                              # ends with "ok"
./run.sh --shadows                    # also migrate new, dev and db introspect, on shadow clusters
nub run capabilities                  # on an empty cluster: whether DSQL still answers as recorded
aws dsql delete-cluster --identifier <id>
```

The URL carries no password: Reylo signs a token for `admin` from the AWS credentials it finds. The script drops what it made, but a cluster costs nothing idle, so delete it when done.

With `--shadows`, `reylo migrate new`, `dev` and `db introspect` run too. Each makes two or three shadow clusters and deletes them, so the run takes several minutes, and the AWS role needs `dsql:CreateCluster`, `GetCluster`, `TagResource` and `DeleteCluster`.

Run `nub run capabilities` on an empty cluster to compare what DSQL answers with `engine/migrate/tests/dsql/capabilities.json`, the record Reylo Migrate's refusals are tested against. It runs every statement there and names each one the cluster now accepts where it refused, or refuses where it accepted. AWS adds to DSQL often, so a statement it now accepts is one Reylo should stop refusing: correct the record and `engine/migrate/src/dsql.rs` together. An entry recorded as `setup` runs for what follows it and isn't compared, and an answer that says nothing of what DSQL supports, such as a missing table or a lost connection, is listed apart. It leaves its tables behind, so run it on a cluster of its own, deleted after.
