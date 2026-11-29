# Aurora DSQL

A live check of Reylo on Amazon Aurora DSQL: `reylo migrate deploy` and `status` on a cluster, an index built `async` waited for, a schema DSQL refuses refused before any change, the queries in `queries/` typed against the cluster and run with `pg`, whose password is a fresh IAM token for each connection, two deploys at once running a migration once, and a unique index whose build fails leaving nothing behind.

It needs a cluster, so it runs by hand, or in `.github/workflows/aurora-dsql.yml` when a maintainer dispatches it, never on a pull request.

```sh
cargo build --release -p reylo-cli    # at the repository root
cd lab/aurora-dsql && nub install
ln -sfn ../../.. node_modules/reylo   # nub install removes the link
aws dsql create-cluster --no-deletion-protection-enabled --tags purpose=reylo-dsql
export DATABASE_URL=postgres://<id>.dsql.<region>.on.aws/postgres AWS_PROFILE=<profile>
./run.sh                              # ends with "ok"
./run.sh --shadows                    # also migrate new, dev and db introspect, on shadow clusters
aws dsql delete-cluster --identifier <id>
```

The URL carries no password: Reylo signs a token for `admin` from the AWS credentials it finds. The script drops what it made, but a cluster costs nothing idle, so delete it when done.

With `--shadows`, `reylo migrate new`, `dev` and `db introspect` run too. Each makes two or three shadow clusters and deletes them, so the run takes several minutes, and the AWS role needs `dsql:CreateCluster`, `GetCluster`, `TagResource` and `DeleteCluster`.
