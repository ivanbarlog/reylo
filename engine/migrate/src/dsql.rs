//! Amazon Aurora DSQL, a Postgres 16 that differs in what a migration may hold and how it runs:
//! one DDL statement per transaction and none beside a row's change, `create index async` whose
//! build is a job of its own, optimistic concurrency that fails a commit (40001) where Postgres
//! waits on a lock, no advisory locks, and no `set lock_timeout`. What it refuses outright is
//! [`refusals`]: checked before any change, as each kind was found refused on a live cluster.

use crate::db::{Db, Ran};
use crate::sql::{split_statements, Statement};
use crate::Error;
use crate::Dialect;

/// How many times a statement that lost an optimistic-concurrency race (40001: another
/// transaction changed the schema or the rows it read) is run again before the run gives up.
const RETRIES: u32 = 5;

/// Runs a migration's statements one at a time, each in a transaction of its own, as DSQL takes a
/// DDL statement: a statement that lost a race to another transaction is run again, and an index
/// built `async` is waited for, so that what follows it, the history's row among it, sees it built.
/// A failure after the first statement may leave the statements before it in place.
pub(crate) async fn run_statements(db: &mut Db, sql: &str) -> Result<(), Ran> {
    let statements = split_statements(sql, Dialect::Postgres);
    for (at, statement) in statements.iter().enumerate() {
        run_one(db, statement).await.map_err(|e| match e {
            Ran::Failed(e) if at > 0 => Ran::Partly(e),
            Ran::Broke(e, _) if at > 0 => Ran::Partly(e),
            other => other,
        })?;
    }
    Ok(())
}

async fn run_one(db: &mut Db, statement: &Statement) -> Result<(), Ran> {
    let mut tries = 0;
    let rows = loop {
        match db.rows_or_breach(&statement.text).await {
            Err(Ran::Failed(e)) if conflicted(&e) && tries < RETRIES => {
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(50 << tries)).await;
            }
            other => break other?,
        }
    };
    if !builds_index_async(statement) {
        return Ok(());
    }
    // `create index async` answers the job that builds the index, which fails on its own, as a
    // unique index does on a duplicate: the index it leaves is invalid, and dropped.
    let Some(job) = rows.first().and_then(|r| r.get("job_id")).map(String::from) else { return Ok(()) };
    wait_for_job(db, &job).await.map_err(Ran::Failed)
}

/// Waits for an asynchronous job of DSQL's (`sys.wait_for_job`), and says why one failed.
pub(crate) async fn wait_for_job(db: &mut Db, job: &str) -> Result<(), Error> {
    let job = crate::db::literal(job);
    let done = db.rows(&format!("call sys.wait_for_job({job})")).await?;
    if done.first().is_some_and(|r| r.flag("succeeded")) {
        return Ok(());
    }
    let why = db.rows(&format!("select status, details, object_name from sys.jobs where job_id = {job}")).await?;
    let row = why.first();
    let index = row.map(|r| r.text("object_name").to_string()).filter(|n| !n.is_empty());
    if let Some(index) = &index {
        let _ = db.exec(&format!("drop index if exists {}", quote(index))).await;
    }
    Err(Error(format!(
        "the index build {} {}: {}",
        index.map(|i| format!("of {i}")).unwrap_or_else(|| format!("job {job}")),
        row.map_or("did not finish", |r| r.text("status")),
        row.map(|r| r.text("details")).filter(|d| !d.is_empty()).unwrap_or("no reason given")
    )))
}

/// Whether DSQL ended a transaction for a conflict with another (SQLSTATE 40001, `OC000` for rows,
/// `OC001` for the schema), which a retry may get past.
pub(crate) fn conflicted(e: &Error) -> bool {
    e.0.contains("(OC000)") || e.0.contains("(OC001)") || e.0.contains("40001")
}

/// Whether a statement is `create [unique] index async`.
pub(crate) fn builds_index_async(statement: &Statement) -> bool {
    let words: Vec<String> = statement.tokens.iter().take(4).map(|t| t.text.to_ascii_lowercase()).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    matches!(words.as_slice(), ["create", "index", "async", ..] | ["create", "unique", "index", "async"])
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
