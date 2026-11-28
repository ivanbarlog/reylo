# Aurora DSQL

A live check of Reylo on Amazon Aurora DSQL: `reylo migrate deploy` and `status` on a cluster, an index built `async` waited for, a schema DSQL refuses refused before any change, and the queries in `queries/` typed against the cluster and run with `pg`, whose password is a fresh IAM token for each connection.

It needs a cluster, so it runs by hand, or in `.github/workflows/aurora-dsql.yml` when a maintainer dispatches it, never on a pull request.

```sh
cargo build --release -p reylo-cli    # at the repository root
cd lab/aurora-dsql && nub install
ln -sfn ../../.. node_modules/reylo   # nub install removes the link
aws dsql create-cluster --no-deletion-protection-enabled --tags purpose=reylo-dsql
export DATABASE_URL=postgres://<id>.dsql.<region>.on.aws/postgres AWS_PROFILE=<profile>
./run.sh                              # ends with "ok"
aws dsql delete-cluster --identifier <id>
```

The URL carries no password: Reylo signs a token for `admin` from the AWS credentials it finds. The script drops what it made, but a cluster costs nothing idle, so delete it when done.

The shadow clusters of `reylo migrate new`, `dev` and `db push` are not run here: each command makes and deletes clusters of its own.
