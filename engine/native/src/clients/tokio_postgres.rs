//! The Postgres engine's needs answered over a `tokio-postgres` client: a describe with the
//! statement's parameter types and each column's type, table and column number, and a catalog
//! query with its parameters bound by the types the server infers for them. The needs of a round
//! are asked together, which the client pipelines over its one connection, and a catalog query kept
//! prepared (`Prepared`) is sent without its prepare, so it waits one round trip rather than two.

use crate::replay::ConcurrentAnswerer;
use crate::{server_errors, AnswerCache, Analysis, AsyncAnswerer, DbError, HostError, HostErrorKind as Kind, ReplayError};
use ::tokio_postgres::error::{Severity, SqlState};
use ::tokio_postgres::types::{ToSql, Type};
use ::tokio_postgres::{Client, Statement};
use reylo_engine_core::database::Database;
use reylo_engine_postgres::schema_fingerprint::UNUSABLE_SCHEMAS_QUERY;
use reylo_engine_postgres::Postgres;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::OnceCell;

/// What a Postgres describe is answered with.
pub type Describe = <Postgres as Database>::Describe;

/// The analysis of `sql`, its needs answered over `client`, each round's together.
pub async fn analyze(client: &Client, sql: &str, cache: &mut AnswerCache<Describe>) -> Result<Analysis, ReplayError<HostError>> {
    replay(sql, Answers(client), cache).await
}

/// As [`analyze`], each catalog query prepared once over `client` and kept in `prepared` for the
/// analyses after it on the same client.
pub async fn analyze_prepared(client: &Client, prepared: &Prepared, sql: &str, cache: &mut AnswerCache<Describe>) -> Result<Analysis, ReplayError<HostError>> {
    replay(sql, PreparedAnswers(client, prepared), cache).await
}

/// The replay over `answers`, failing with the lock timeout wherever one stopped a round. A round
/// that stops at a lock timeout fails with an error asked before it where one has settled, such as a
/// describe cancelled while it waited on the same lock; the session still has the round's later
/// describes queued behind that lock, and only a [`Kind::Locked`] error tells the caller to open
/// another.
async fn replay<A: ConcurrentAnswerer<Describe, Error = HostError> + Sync>(sql: &str, answers: A, cache: &mut AnswerCache<Describe>) -> Result<Analysis, ReplayError<HostError>> {
    let watched = Watched { answers, locked: OnceLock::new() };
    let result = crate::replay::run_concurrent::<Postgres, _>(sql, &watched, cache).await;
    match (result, watched.locked.into_inner()) {
        (Err(ReplayError::Host(_)), Some(locked)) => Err(ReplayError::Host(locked)),
        (result, _) => result,
    }
}

/// A replay's answers, and the lock timeout one of them answered with.
struct Watched<A> {
    answers: A,
    locked: OnceLock<HostError>,
}

impl<A: ConcurrentAnswerer<Describe, Error = HostError> + Sync> ConcurrentAnswerer<Describe> for Watched<A> {
    type Error = HostError;

    fn describe(&self, sql: &str) -> impl Future<Output = Result<Result<Describe, DbError>, HostError>> + Send {
        let asked = self.answers.describe(sql);
        async move {
            self.watch(asked.await)
        }
    }

    fn query(&self, sql: &str, params: &[Value]) -> impl Future<Output = Result<Result<Vec<Vec<Value>>, DbError>, HostError>> + Send {
        let asked = self.answers.query(sql, params);
        async move { self.watch(asked.await) }
    }

    fn ends_session(&self, error: &HostError) -> bool {
        self.answers.ends_session(error)
    }
}

impl<A> Watched<A> {
    /// `answered`, its lock timeout kept.
    fn watch<T>(&self, answered: Result<T, HostError>) -> Result<T, HostError> {
        if let Err(e) = &answered {
            if e.kind == Kind::Locked {
                let _ = self.locked.set(e.clone());
            }
        }
        answered
    }
}

/// The catalog queries prepared over one client, by their text. A text several needs of one round
/// ask for is prepared once, the others waiting on that prepare. The statements belong to the client
/// they were prepared on, so a client opened again starts with an empty one.
#[derive(Default)]
pub struct Prepared(Mutex<HashMap<String, Arc<OnceCell<Statement>>>>);

impl Prepared {
    async fn statement(&self, client: &Client, sql: &str) -> Result<Statement, ::tokio_postgres::Error> {
        let kept = self.0.lock().unwrap_or_else(|e| e.into_inner()).entry(sql.to_string()).or_default().clone();
        kept.get_or_try_init(|| client.prepare(sql)).await.cloned()
    }
}

/// The engine's needs, answered over a client, each catalog query prepared again each time.
pub struct Answers<'a>(pub &'a Client);

/// The engine's needs, answered over a client, each catalog query prepared once in a [`Prepared`].
pub struct PreparedAnswers<'a>(pub &'a Client, pub &'a Prepared);

impl AsyncAnswerer<Describe> for Answers<'_> {
    type Error = HostError;

    fn describe(&mut self, sql: &str) -> impl Future<Output = Result<Result<Describe, DbError>, HostError>> + Send {
        ConcurrentAnswerer::describe(&*self, sql)
    }

    fn query(&mut self, sql: &str, params: &[Value]) -> impl Future<Output = Result<Result<Vec<Vec<Value>>, DbError>, HostError>> + Send {
        ConcurrentAnswerer::query(&*self, sql, params)
    }
}

impl ConcurrentAnswerer<Describe> for Answers<'_> {
    type Error = HostError;

    fn describe(&self, sql: &str) -> impl Future<Output = Result<Result<Describe, DbError>, HostError>> + Send {
        describe(self.0, sql)
    }

    fn query(&self, sql: &str, params: &[Value]) -> impl Future<Output = Result<Result<Vec<Vec<Value>>, DbError>, HostError>> + Send {
        query(self.0, None, sql, params)
    }

    // A prepare dropped after its Parse is sent has no statement to close, so on a session that goes on it is left to finish.
    // A lock timeout ends the round too: the describes queued behind it would each wait out the
    // same lock, so the caller leaves the connection to them and opens another.
    fn ends_session(&self, error: &HostError) -> bool {
        self.0.is_closed() || matches!(error.kind, Kind::Ended | Kind::Locked)
    }
}

impl AsyncAnswerer<Describe> for PreparedAnswers<'_> {
    type Error = HostError;

    fn describe(&mut self, sql: &str) -> impl Future<Output = Result<Result<Describe, DbError>, HostError>> + Send {
        ConcurrentAnswerer::describe(&*self, sql)
    }

    fn query(&mut self, sql: &str, params: &[Value]) -> impl Future<Output = Result<Result<Vec<Vec<Value>>, DbError>, HostError>> + Send {
        ConcurrentAnswerer::query(&*self, sql, params)
    }
}

impl ConcurrentAnswerer<Describe> for PreparedAnswers<'_> {
    type Error = HostError;

    fn describe(&self, sql: &str) -> impl Future<Output = Result<Result<Describe, DbError>, HostError>> + Send {
        describe(self.0, sql)
    }

    fn query(&self, sql: &str, params: &[Value]) -> impl Future<Output = Result<Result<Vec<Vec<Value>>, DbError>, HostError>> + Send {
        query(self.0, Some(self.1), sql, params)
    }

    fn ends_session(&self, error: &HostError) -> bool {
        self.0.is_closed() || matches!(error.kind, Kind::Ended | Kind::Locked)
    }
}

/// A statement described over `client`: its parameters' types, and each column's type, table and column number.
async fn describe(client: &Client, sql: &str) -> Result<Result<Describe, DbError>, HostError> {
    match client.prepare(sql).await {
        Ok(stmt) => {
            let params: Vec<u32> = stmt.params().iter().map(Type::oid).collect();
            let columns: Vec<Value> = stmt
                .columns()
                .iter()
                .map(|c| json!({ "name": c.name(), "oid": c.type_().oid(), "table": c.table_oid().unwrap_or(0), "attnum": c.column_id().map_or(0, i32::from), "typmod": c.type_modifier() }))
                .collect();
            serde_json::from_value(json!({ "params": params, "columns": columns })).map(Ok).map_err(|e| HostError::new(Kind::Host, e.to_string()))
        }
        Err(e) => match e.as_db_error() {
            // The session's end rather than the statement's answer: the replay ends as on a
            // lost connection, and nothing is kept as the statement's error.
            Some(d) if ended(&e) => Err(HostError::new(Kind::Ended, format!("{ENDED}: {}", pg_message(&e))).code(d.code().code())),
            // Another session's lock on a table the statement names, waited for until `lock_timeout`:
            // not the statement's answer either, so nothing is kept as its error, and the next
            // analysis asks again. The server cannot say which session it waited for once the wait
            // has ended, so none is named.
            Some(d) if *d.code() == SqlState::LOCK_NOT_AVAILABLE => Err(HostError::new(Kind::Locked, LOCKED).code(d.code().code())),
            // A describe cancelled, as by a `statement_timeout` shorter than the lock wait or a
            // `pg_cancel_backend` while it waited on such a lock: a describe runs nothing, so the
            // cancel says nothing of the statement either, and nothing is kept as its error.
            Some(d) if *d.code() == SqlState::QUERY_CANCELED => Err(HostError::new(Kind::Transient, format!("The server cancelled the analysis of this statement: {}", pg_message(&e))).code(d.code().code())),
            // A statement the client named itself, left by another client on the session or gone from
            // it, as on a transaction pooler that shares server sessions between clients.
            Some(d) if pooled(d) => Err(shared(&e)),
            // Any other error that is not the statement's, as the deadlock a describe waiting on one
            // table while another session waits on the table it holds is chosen to end: the next
            // analysis asks again.
            Some(d) if !server_errors::postgres(d.code().code()) => Err(HostError::new(Kind::Transient, format!("The server failed the analysis of this statement for a reason of its own, so run it again: {}", pg_message(&e))).code(d.code().code())),
            Some(d) => {
                let position = match d.position() {
                    Some(::tokio_postgres::error::ErrorPosition::Original(p)) => Some(*p as usize),
                    _ => None,
                };
                Ok(Err(DbError { message: d.message().to_string(), code: Some(d.code().code().to_string()), position }))
            }
            // Not the database's answer: the connection, which ends the replay.
            None => Err(HostError::new(Kind::Lost, format!("the describe did not reach the server: {e}"))),
        },
    }
}

/// The rows of a catalog query over `client`, its statement taken from `prepared` where there is one.
/// A privilege the session's role lacks (42501) is an answer where it is of a schema a name is looked
/// up in ([`refusal`]), and fails the analysis where it is of the catalog itself. Any other error
/// fails the analysis.
async fn query(client: &Client, prepared: Option<&Prepared>, sql: &str, params: &[Value]) -> Result<Result<Vec<Vec<Value>>, DbError>, HostError> {
    let failed = |what: &str, e: ::tokio_postgres::Error| {
        let code = e.as_db_error().map(|d| d.code().code().to_string());
        let error = match e.as_db_error() {
            _ if ended(&e) => HostError::new(Kind::Ended, format!("{ENDED}: {}", pg_message(&e))),
            Some(d) if pooled(d) => return shared(&e),
            Some(d) if *d.code() == SqlState::LOCK_NOT_AVAILABLE => HostError::new(Kind::Locked, LOCKED),
            _ => HostError::new(Kind::Catalog, format!("catalog query {what}: {}\n    {sql}", pg_message(&e))),
        };
        HostError { code, ..error }
    };
    let stmt = match prepared {
        Some(prepared) => prepared.statement(client, sql).await,
        None => client.prepare(sql).await,
    };
    let stmt = match stmt {
        Ok(stmt) => stmt,
        Err(e) => return refusal(client, &e, params).await.unwrap_or_else(|| Err(failed("failed to prepare", e))).map(Err),
    };
    let mut values: Vec<Box<dyn ToSql + Sync + Send>> = Vec::new();
    for (ty, value) in stmt.params().iter().zip(params) {
        values.push(bind(ty, value).ok_or_else(|| HostError::new(Kind::Host, format!("cannot bind {value} as {ty} for the catalog query\n    {sql}")))?);
    }
    let refs: Vec<&(dyn ToSql + Sync)> = values.iter().map(|v| v.as_ref() as &(dyn ToSql + Sync)).collect();
    let rows = match client.query(&stmt, &refs).await {
        Ok(rows) => rows,
        Err(e) => return refusal(client, &e, params).await.unwrap_or_else(|| Err(failed("failed", e))).map(Err),
    };
    Ok(Ok(rows.iter().map(|row| (0..row.len()).map(|i| cell(row, i)).collect()).collect()))
}

/// What a catalog query refused for a privilege the session's role lacks (42501) is: `None` for any
/// other error. The server raises 42501 alike for USAGE on a schema a name is looked up in and for
/// EXECUTE or SELECT on anything of the catalog's own, with words in the server's language alone to
/// tell them apart; but a schema refuses a lookup only of a name qualified by it (a search path
/// passes over a schema the role may not use), so the refusal is a schema's where a name among the
/// query's parameters is qualified by one the role may not use. That is the catalog as the role
/// sees it, an answer, which the schema's fingerprint holds too: a statement that names such a
/// schema is refused by its own describe, which says so at its place, and one that reaches it only
/// through a view is analyzed without what the role may not read, which each reader of a refused
/// query takes as unknown. Any other refusal is of the catalog, and the analysis cannot be made.
/// Asking which schemas the role may not use is a catalog query too: one the server refuses for a
/// privilege is a refusal of the catalog, and one it cannot answer (the session ended, or a
/// transaction of the caller's the refusal aborted) leaves the refusal `None`.
async fn refusal(client: &Client, e: &::tokio_postgres::Error, params: &[Value]) -> Option<Result<DbError, HostError>> {
    fn privilege(e: &::tokio_postgres::Error) -> Option<&::tokio_postgres::error::DbError> {
        e.as_db_error().filter(|d| *d.code() == SqlState::INSUFFICIENT_PRIVILEGE)
    }
    let catalog = |e: &::tokio_postgres::Error| HostError::new(Kind::Catalog, format!("The type check's role may not use part of the catalog the analysis reads: {}. Grant it, or run the type check as a role that may", pg_message(e))).code(SqlState::INSUFFICIENT_PRIVILEGE.code());
    // A server that bounds what a query may spend (Aurora DSQL's 128 MB of temporary space,
    // program_limit_exceeded) answers a catalog query it cannot run, which its readers take as unknown.
    if let Some(d) = e.as_db_error().filter(|d| *d.code() == SqlState::PROGRAM_LIMIT_EXCEEDED) {
        return Some(Ok(DbError { message: d.message().to_string(), code: Some(d.code().code().to_string()), position: None }));
    }
    let d = privilege(e)?;
    let answer = DbError { message: d.message().to_string(), code: Some(d.code().code().to_string()), position: None };
    let mut schemas = Vec::new();
    params.iter().for_each(|param| qualifiers(param, &mut schemas));
    let unusable = if schemas.is_empty() {
        Vec::new()
    } else {
        match client.query(UNUSABLE_SCHEMAS_QUERY, &[&schemas]).await {
            Ok(rows) => rows,
            Err(probe) if privilege(&probe).is_some() => return Some(Err(catalog(&probe))),
            Err(_) => return None,
        }
    };
    Some(if unusable.is_empty() { Err(catalog(e)) } else { Ok(answer) })
}

/// The schema each name among `value`'s strings is qualified by, as the server reads a name: a
/// part in double quotes as written (a doubled quote one), any other with its ASCII letters folded
/// to lowercase, as a database in a multibyte encoding folds them, and the schema the part before
/// the last.
fn qualifiers(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(name) => {
            let mut parts = vec![String::new()];
            let mut chars = name.chars().peekable();
            let mut quoted = false;
            while let Some(c) = chars.next() {
                match c {
                    '"' if quoted && chars.peek() == Some(&'"') => {
                        chars.next();
                        parts.last_mut().expect("one part at least").push('"');
                    }
                    '"' => quoted = !quoted,
                    '.' if !quoted => parts.push(String::new()),
                    c if quoted => parts.last_mut().expect("one part at least").push(c),
                    c => parts.last_mut().expect("one part at least").push(c.to_ascii_lowercase()),
                }
            }
            if parts.len() >= 2 {
                out.push(parts[parts.len() - 2].clone());
            }
        }
        Value::Array(items) => items.iter().for_each(|item| qualifiers(item, out)),
        _ => {}
    }
}

/// One parameter of a catalog query, by the type the server inferred from the cast in its text.
fn bind(ty: &Type, value: &Value) -> Option<Box<dyn ToSql + Sync + Send>> {
    let items = || value.as_array().cloned().unwrap_or_default();
    Some(match *ty {
        Type::OID_ARRAY => Box::new(items().iter().map(|v| v.as_u64().map(|n| n as u32)).collect::<Option<Vec<u32>>>()?),
        Type::INT2_ARRAY => Box::new(items().iter().map(|v| v.as_i64().map(|n| n as i16)).collect::<Option<Vec<i16>>>()?),
        Type::INT4_ARRAY => Box::new(items().iter().map(|v| v.as_i64().map(|n| n as i32)).collect::<Option<Vec<i32>>>()?),
        Type::INT8_ARRAY => Box::new(items().iter().map(|v| v.as_i64()).collect::<Option<Vec<i64>>>()?),
        Type::TEXT_ARRAY | Type::NAME_ARRAY | Type::VARCHAR_ARRAY => Box::new(items().iter().map(|v| v.as_str().map(String::from)).collect::<Option<Vec<String>>>()?),
        Type::TEXT | Type::VARCHAR | Type::NAME => Box::new(value.as_str().map(String::from).unwrap_or_else(|| value.to_string())),
        Type::OID => Box::new(value.as_u64()? as u32),
        Type::INT2 => Box::new(value.as_i64()? as i16),
        Type::INT4 => Box::new(value.as_i64()? as i32),
        Type::INT8 => Box::new(value.as_i64()?),
        Type::BOOL => Box::new(value.as_bool()?),
        _ => return None,
    })
}

/// One value of a catalog row as JSON, by its column's type.
fn cell(row: &::tokio_postgres::Row, i: usize) -> Value {
    fn array<T: Into<Value>>(items: Option<Vec<Option<T>>>) -> Option<Value> {
        items.map(|items| Value::Array(items.into_iter().map(|v| v.map_or(Value::Null, Into::into)).collect()))
    }
    let value = match *row.columns()[i].type_() {
        Type::BOOL => row.get::<_, Option<bool>>(i).map(Value::from),
        Type::INT2 => row.get::<_, Option<i16>>(i).map(Value::from),
        Type::INT4 => row.get::<_, Option<i32>>(i).map(Value::from),
        Type::INT8 => row.get::<_, Option<i64>>(i).map(Value::from),
        Type::OID => row.get::<_, Option<u32>>(i).map(Value::from),
        Type::TEXT | Type::VARCHAR | Type::NAME | Type::BPCHAR | Type::CHAR => row.get::<_, Option<String>>(i).map(Value::from),
        Type::TEXT_ARRAY | Type::VARCHAR_ARRAY | Type::NAME_ARRAY => array(row.get::<_, Option<Vec<Option<String>>>>(i)),
        Type::INT2_ARRAY => array(row.get::<_, Option<Vec<Option<i16>>>>(i)),
        Type::INT4_ARRAY => array(row.get::<_, Option<Vec<Option<i32>>>>(i)),
        Type::INT8_ARRAY => array(row.get::<_, Option<Vec<Option<i64>>>>(i)),
        Type::OID_ARRAY => array(row.get::<_, Option<Vec<Option<u32>>>>(i)),
        Type::BOOL_ARRAY => array(row.get::<_, Option<Vec<Option<bool>>>>(i)),
        // What the server-side extension answers with: its version, a whole analysis and a round's needs.
        Type::JSON | Type::JSONB => row.get::<_, Option<Value>>(i),
        ref other => panic!("a catalog query answered a column of type {other}, which no host binds"),
    };
    value.unwrap_or(Value::Null)
}

/// How the message of a host error that is the session's end opens.
const ENDED: &str = "the server ended the session";

/// The message of a lock timeout: a describe waited until `lock_timeout` for another session's lock
/// on a table the statement names.
const LOCKED: &str = "A table this statement names is locked by another session, and the analysis stopped waiting for it at lock_timeout. Run it again once the lock is released: pg_locks lists the session that holds it";

/// Whether `d` says the session is shared between clients, as a transaction pooler shares it, so
/// that the statements the client prepares do not stay on it: one the client named already there
/// (42P05), or one gone (26000). Neither is ever a statement's own answer to a describe or a catalog
/// query: the server looks up the name an `EXECUTE` gives only when it runs, and a describe of one
/// that names no prepared statement answers with no columns.
pub(crate) fn pooled(d: &::tokio_postgres::error::DbError) -> bool {
    *d.code() == SqlState::DUPLICATE_PSTATEMENT || *d.code() == SqlState::INVALID_SQL_STATEMENT_NAME
}

/// The error of a session shared between clients ([`pooled`]).
pub(crate) fn shared(e: &::tokio_postgres::Error) -> HostError {
    let error = HostError::new(Kind::Shared, format!("The server's session is shared between clients, as a transaction pooler shares it, so the statements the analysis prepares do not stay on it: point direct_url in .reylo.yaml at a session pooler or the direct connection. The server answered: {}", pg_message(e)));
    HostError { code: e.as_db_error().map(|d| d.code().code().to_string()), ..error }
}

/// Whether `e` is the server ending the session, rather than its answer to what it was asked: a
/// FATAL or PANIC error, by its severity as the server names it in every language, or one of the
/// connection-exception class 08.
pub fn ended(e: &::tokio_postgres::Error) -> bool {
    e.as_db_error().is_some_and(|d| matches!(d.parsed_severity(), Some(Severity::Fatal | Severity::Panic)) || d.code().code().starts_with("08"))
}

fn pg_message(e: &::tokio_postgres::Error) -> String {
    e.as_db_error().map(|d| format!("{} ({})", d.message(), d.code().code())).unwrap_or_else(|| e.to_string())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The URL of a stand-in for a server that answers with one error, `fields` by their letters: the
    /// connection's start, or with `late`, the first statement asked of it. A real one sends a message
    /// in another language only where its system has the locale.
    pub(crate) fn refusing(late: bool, fields: &'static [(u8, &'static str)]) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("postgres://app@{}/app?sslmode=disable", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut body: Vec<u8> = fields.iter().flat_map(|(letter, text)| [&[*letter], text.as_bytes(), &[0]].concat()).collect();
            body.push(0);
            let error = [b"E".as_slice(), &(body.len() as u32 + 4).to_be_bytes(), &body].concat();
            let ready = b"Z\x00\x00\x00\x05I";
            let mut asked = [0; 8192];
            let _ = socket.read(&mut asked);
            if late {
                socket.write_all(&[b"R\x00\x00\x00\x08\x00\x00\x00\x00".as_slice(), ready].concat()).unwrap();
                let _ = socket.read(&mut asked);
                socket.write_all(&[error.as_slice(), ready].concat()).unwrap();
                let _ = socket.read(&mut asked);
            } else {
                socket.write_all(&error).unwrap();
            }
        });
        url
    }

    /// A describe's error from [`refusing`], and a catalog query's.
    fn refused(fields: &'static [(u8, &'static str)]) -> [HostError; 2] {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        [false, true].map(|query| {
            runtime.block_on(async {
                let (client, connection) = ::tokio_postgres::connect(&refusing(true, fields), ::tokio_postgres::NoTls).await.expect("the stand-in");
                tokio::spawn(connection);
                if query { ConcurrentAnswerer::query(&Answers(&client), "select 1", &[]).await.expect_err("a host error") } else { ConcurrentAnswerer::describe(&Answers(&client), "select 1").await.expect_err("a host error") }
            })
        })
    }

    /// What a server in German or Russian says is read by its code and its severity, never its words.
    #[test]
    fn an_error_is_read_the_same_in_every_language() {
        for e in refused(&[(b'S', "FEHLER"), (b'V', "ERROR"), (b'C', "26000"), (b'M', "Prepared Statement »s0« existiert nicht")]) {
            assert_eq!((e.kind, e.code.as_deref()), (Kind::Shared, Some("26000")), "{e}");
        }
        for e in refused(&[(b'S', "FEHLER"), (b'V', "ERROR"), (b'C', "42P05"), (b'M', "Prepared Statement »s0« existiert bereits")]) {
            assert_eq!((e.kind, e.code.as_deref()), (Kind::Shared, Some("42P05")), "{e}");
        }
        for e in refused(&[(b'S', "ВАЖНО"), (b'V', "FATAL"), (b'C', "57P01"), (b'M', "закрытие подключения по команде администратора")]) {
            assert_eq!((e.kind, e.code.as_deref()), (Kind::Ended, Some("57P01")), "{e}");
        }
        for fields in [&[(b'S', "ПАНИКА"), (b'V', "PANIC"), (b'C', "57P02"), (b'M', "x")], &[(b'S', "ОШИБКА"), (b'V', "ERROR"), (b'C', "08006"), (b'M', "x")]] {
            for e in refused(fields) {
                assert_eq!(e.kind, Kind::Ended, "{e}");
            }
        }
        for e in refused(&[(b'S', "ОШИБКА"), (b'V', "ERROR"), (b'C', "55P03"), (b'M', "выполнение оператора отменено из-за тайм-аута блокировки")]) {
            assert_eq!((e.kind, e.code.as_deref()), (Kind::Locked, Some("55P03")), "{e}");
        }
    }

    /// Run against the server `REYLO_TEST_PG` names, skipped where it is not set: a statement gone from
    /// the session is the session's, and the describe of an `EXECUTE` of no statement is no error.
    #[test]
    fn a_statement_gone_from_the_session_is_the_sessions() {
        let Ok(url) = std::env::var("REYLO_TEST_PG") else {
            eprintln!("skipped: REYLO_TEST_PG is not set");
            return;
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(async {
            let (client, connection) = ::tokio_postgres::connect(&url, ::tokio_postgres::NoTls).await.expect("the test server");
            tokio::spawn(connection);
            let prepared = Prepared::default();
            let answers = PreparedAnswers(&client, &prepared);
            let sql = "select 1::pg_catalog.int4";
            assert_eq!(ConcurrentAnswerer::query(&answers, sql, &[]).await.unwrap().unwrap(), [[json!(1)]]);
            client.batch_execute("deallocate all").await.unwrap();
            let gone = ConcurrentAnswerer::query(&answers, sql, &[]).await.unwrap_err();
            assert_eq!((gone.kind, gone.code.as_deref()), (Kind::Shared, Some("26000")), "{gone}");
            assert!(ConcurrentAnswerer::describe(&answers, "execute missing").await.unwrap().is_ok());
        });
    }

    /// A name's schema, as the server reads the name: quoted parts as written, others folded.
    #[test]
    fn a_names_schema_is_read_as_the_server_reads_it() {
        let schemas = |value: Value| {
            let mut out = Vec::new();
            qualifiers(&value, &mut out);
            out
        };
        assert_eq!(schemas(json!(["Hidden.items", "items", "\"My.Schema\".t", "db.s.t", "\"a\"\"b\".t", "Émoi.seq"])), ["hidden", "My.Schema", "s", "a\"b", "Émoi"]);
        assert_eq!(schemas(json!([3, null, "f"])), Vec::<String>::new());
    }

    /// The futures' outputs, the futures polled together as a round's needs are.
    async fn together<F: Future>(futures: Vec<F>) -> Vec<F::Output> {
        let mut futures: Vec<_> = futures.into_iter().map(Box::pin).collect();
        let mut outputs: Vec<Option<F::Output>> = futures.iter().map(|_| None).collect();
        std::future::poll_fn(|cx| {
            for (future, output) in futures.iter_mut().zip(outputs.iter_mut()) {
                if output.is_none() {
                    if let std::task::Poll::Ready(value) = future.as_mut().poll(cx) {
                        *output = Some(value);
                    }
                }
            }
            if outputs.iter().all(Option::is_some) { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
        })
        .await;
        outputs.into_iter().map(|output| output.expect("settled")).collect()
    }

    /// Run against the server `REYLO_TEST_PG` names, skipped where it is not set.
    #[test]
    fn a_catalog_query_asked_several_times_in_one_round_is_prepared_once() {
        let Ok(url) = std::env::var("REYLO_TEST_PG") else {
            eprintln!("skipped: REYLO_TEST_PG is not set");
            return;
        };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("a runtime");
        runtime.block_on(async {
            let (client, connection) = ::tokio_postgres::connect(&url, ::tokio_postgres::NoTls).await.expect("the test server");
            tokio::spawn(connection);
            let prepared = Prepared::default();
            let answers = PreparedAnswers(&client, &prepared);
            // Each answer counts the statements the session holds as it runs: one, from the first
            // round on, however many of the round ask for the same text.
            let sql = "select $1::pg_catalog.int4, (select count(*)::pg_catalog.int4 from pg_catalog.pg_prepared_statements)";
            let params: Vec<Vec<Value>> = (0..10).map(|i| vec![json!(i)]).collect();
            for _ in 0..2 {
                let answered = together(params.iter().map(|p| ConcurrentAnswerer::query(&answers, sql, p)).collect()).await;
                let rows: Vec<Vec<Vec<Value>>> = answered.into_iter().map(|a| a.expect("no host error").expect("no database error")).collect();
                assert_eq!(rows, (0..10).map(|i| vec![vec![json!(i), json!(1)]]).collect::<Vec<_>>());
            }
        });
    }
}
