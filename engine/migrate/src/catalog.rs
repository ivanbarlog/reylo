//! Each database's catalog as canonical text: one line per object or property, sorted, so that two
//! databases built differently compare equal exactly when their schemas are the same. The server's
//! own renderings (Postgres's `pg_get_*def`, MySQL's information_schema, SQLite's stored `create`
//! text, rendered again token by token) are kept as they are, with internal references resolved to
//! names. Columns are compared as a set, by name; what changes as rows are written (a sequence's
//! current value, MySQL's next AUTO_INCREMENT, `sqlite_sequence`) is left out, and so are the history
//! tables, Reylo's own and other migration tools'.

use crate::db::{literal, Db, Row};
use crate::sql::{tokenize, Token, TokenKind};
use crate::{Dialect, Error};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub const HISTORY_TABLE: &str = "__reylo_migrations";

/// The history tables other migration tools keep, each left out as Reylo's own is: no catalog, diff,
/// dump or wipe reads them. A project that moves to Reylo Migrate starts from its own schema, and a
/// database that still holds its old tool's table, which that tool may go on reading until the move
/// is done, matches the files. Each is known by a name no table of an application's takes, in any
/// case, since a tool may write it in capitals (Liquibase's `DATABASECHANGELOG`) and MySQL keeps a
/// name's case where its files do; a generic one (TypeORM's `migrations`) is not listed.
pub const OTHER_HISTORY_TABLES: &[&str] = &[
    // Prisma Migrate.
    "_prisma_migrations",
    // Drizzle Kit, on Postgres in a schema of its own, `drizzle`.
    "__drizzle_migrations",
    // Knex.
    "knex_migrations",
    "knex_migrations_lock",
    // Kysely.
    "kysely_migration",
    "kysely_migration_lock",
    // node-pg-migrate.
    "pgmigrations",
    // Sequelize.
    "SequelizeMeta",
    // MikroORM.
    "mikro_orm_migrations",
    // Rails, Ecto, golang-migrate and dbmate; `ar_internal_metadata` is Rails' own.
    "schema_migrations",
    "ar_internal_metadata",
    // Flyway.
    "flyway_schema_history",
    // Liquibase.
    "databasechangelog",
    "databasechangeloglock",
    // goose.
    "goose_db_version",
    // SQLx.
    "_sqlx_migrations",
    // Diesel.
    "__diesel_schema_migrations",
    // Alembic.
    "alembic_version",
    // Django.
    "django_migrations",
    // Entity Framework Core.
    "__EFMigrationsHistory",
    // Atlas, on Postgres in a schema of its own of the same name.
    "atlas_schema_revisions",
];

/// Every history table's name in lowercase as a SQL list: Reylo's own and other tools'.
fn history_names() -> String {
    [HISTORY_TABLE].iter().chain(OTHER_HISTORY_TABLES).map(|t| format!("'{}'", t.to_ascii_lowercase())).collect::<Vec<_>>().join(", ")
}

/// A condition on a column of table names that holds for every name but a history table's,
/// [`HISTORY_TABLE`] or one of [`OTHER_HISTORY_TABLES`], in any case. It reads alike in every
/// dialect.
pub(crate) fn not_history(column: &str) -> String {
    format!("lower({column}) not in ({})", history_names())
}

/// The tables another tool keeps in the connected MySQL database, by name: the tables and views
/// Vitess (PlanetScale) renames or makes as it changes a schema and keeps for days after
/// (`_vt_hld_…_` and the other states of its table lifecycle, `_vt_vrp_…_` for a change it copies,
/// and the forms it used before version 20), each named by a UUID and a timestamp in a frame no
/// application's name takes; and gh-ost's changelog, checkpoint and cut-over sentry, each by its name
/// and its own definition. A copy of an application's table a tool leaves (gh-ost's `_<t>_del`,
/// pt-online-schema-change's `_<t>_old`) is told by its name alone, which an application may take, so
/// it is read as any other. The project's `migrate.exclude.tables` names more, in any case. They are
/// read and matched here, outside the queries that leave them out:
/// Vitess refuses a subquery correlated with an outer query on `information_schema`.
pub(crate) async fn mysql_tool_tables(db: &mut Db) -> Result<Vec<String>, Error> {
    if db.dialect() != Dialect::Mysql {
        return Ok(Vec::new());
    }
    in_flights(db, &[], &[], MYSQL_LEAST_PACKET, mysql_tool_tables_in).await
}

/// [`mysql_tool_tables`], over a catalog's reads.
fn mysql_tool_tables_in(reads: &mut Reads) -> Result<Vec<String>, Error> {
    static VITESS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:_vt_(?:hld|prg|evc|drp|vrp)_[0-9a-f]{32}_[0-9]{14}_|(?i:_vt_(?:hold|purge|evac|drop))_[0-9a-f]{32}_[0-9]{14}|_[0-9a-f]{8}_[0-9a-f]{4}_[0-9a-f]{4}_[0-9a-f]{4}_[0-9a-f]{12}_[0-9]{14}_(?:gho|ghc|del|new|vrepl))$").expect("a valid pattern")
    });
    let checkpoints: BTreeSet<String> = reads
        .rows("select table_name as n from information_schema.columns where table_schema = database() and ordinal_position = 1 and column_name = 'gh_ost_chk_id'")?
        .iter()
        .map(|r| r.text("n").to_string())
        .collect();
    let tables = reads.rows("select table_name as n, table_comment as c from information_schema.tables where table_schema = database()")?;
    let exclude = crate::exclude::current();
    // The project's list names a table as the server compares its names: in any case where it folds
    // them (`lower_case_table_names` 1 or 2), else in its own.
    let fold = exclude.tables.is_empty() || reads.rows("select @@lower_case_table_names as l").ok().and_then(|rows| rows.first().map(|r| r.text("l") != "0")).unwrap_or(true);
    Ok(tables
        .iter()
        .filter(|r| {
            let (name, comment) = (r.text("n"), r.text("c"));
            let ghost = |suffix: &str| name.len() > suffix.len() + 1 && name.starts_with('_') && name.ends_with(suffix);
            VITESS.is_match(name)
                || exclude.tables.iter().any(|p| crate::exclude::matches(p, name, fold))
                || (ghost("_ghc") && comment == "gh-ost changelog")
                || (ghost("_del") && comment == "ghost-cut-over-sentry")
                || (ghost("_ghk") && checkpoints.contains(name))
        })
        .map(|r| r.text("n").to_string())
        .collect())
}

/// A condition on a column of MySQL table names that holds for every table of the project's: no
/// history table ([`not_history`]) and none of `tools`, another tool's ([`mysql_tool_tables`]). Every
/// catalog, diff, dump and wipe of a MySQL database reads its tables through this one condition.
pub(crate) fn mysql_project(column: &str, tools: &[String]) -> String {
    if tools.is_empty() {
        return not_history(column);
    }
    // Each name as its bytes, which no SQL mode reads otherwise: a backslash in a quoted string is an
    // escape under MySQL's default mode and a character under NO_BACKSLASH_ESCAPES.
    let names = tools.iter().map(|t| format!("x'{}'", t.bytes().map(|b| format!("{b:02x}")).collect::<String>())).collect::<Vec<_>>().join(", ");
    format!("{} and cast({column} as binary) not in ({names})", not_history(column))
}

/// A condition on an `information_schema.triggers` row that holds for every trigger of the project's:
/// on a table of its own ([`mysql_project`]), and none an online schema change left on the table it
/// copied, which writes to that copy: pt-online-schema-change's `pt_osc_<database>_<table>_ins`,
/// `_upd` and `_del` (`rt_pt_osc_…` reversed), whose body replaces into or deletes from `_<table>_new`
/// or `_<table>_old`, and LHM's `lhmt_ins_<table>` and the like, whose body writes to `lhmn_<table>`.
/// Each tool cuts its copy's name to MySQL's 64 characters, and pt-online-schema-change puts up to ten
/// underscores before it, so the body is held to the copy's name as far as every such cut keeps it.
/// Each is told by its name and the copy its body names; one named so that writes elsewhere is the
/// project's. None the project's `migrate.exclude.triggers` names is either.
pub(crate) fn mysql_project_trigger(tools: &[String]) -> String {
    format!(
        "{} and not ((trigger_name like 'pt!_osc!_%' escape '!' or trigger_name like 'rt!_pt!_osc!_%' escape '!')
            and (trigger_name like '%!_ins' escape '!' or trigger_name like '%!_upd' escape '!' or trigger_name like '%!_del' escape '!')
            and (upper(action_statement) like '%DELETE IGNORE FROM%' or upper(action_statement) like '%REPLACE INTO%')
            and (locate(left(concat('_', lower(event_object_table), '_new'), 55), lower(action_statement)) > 0 or locate(left(concat('_', lower(event_object_table), '_old'), 55), lower(action_statement)) > 0))
          and not ((trigger_name like 'lhmt!_ins!_%' escape '!' or trigger_name like 'lhmt!_upd!_%' escape '!' or trigger_name like 'lhmt!_del!_%' escape '!')
            and locate(left(concat('lhmn_', lower(event_object_table)), 64), lower(action_statement)) > 0)
          and not {}",
        mysql_project("event_object_table", tools),
        crate::exclude::named("trigger_name", &crate::exclude::current().triggers)
    )
}

/// A condition on an `information_schema.routines` row that holds for every routine of the project's:
/// none the project's `migrate.exclude.functions` or `.procedures` names.
pub(crate) fn mysql_project_routine() -> String {
    let exclude = crate::exclude::current();
    format!(
        "not (routine_type = 'FUNCTION' and {}) and not (routine_type = 'PROCEDURE' and {})",
        crate::exclude::named("routine_name", &exclude.functions),
        crate::exclude::named("routine_name", &exclude.procedures)
    )
}

/// A condition on an `information_schema.events` row that holds for every event of the project's:
/// none the project's `migrate.exclude.events` names.
pub(crate) fn mysql_project_event() -> String {
    format!("not {}", crate::exclude::named("event_name", &crate::exclude::current().events))
}

/// Whether `name` is a history table's, Reylo's own or another tool's, in any case.
pub(crate) fn is_history(name: &str) -> bool {
    [HISTORY_TABLE].iter().chain(OTHER_HISTORY_TABLES).any(|t| t.eq_ignore_ascii_case(name))
}

/// The tables a tool other than a migration tool makes in a Postgres database it works on, in any
/// schema, each known by a name no table of an application's takes, and left out as a history table
/// is: AWS DMS's, which it never removes (the DDL capture's and the heartbeat on a source, and its
/// control tables on a target), and Qlik Replicate's, from which DMS came.
pub const PG_TOOL_TABLES: &[&str] = &[
    "awsdms_ddl_audit",
    "awsdms_heartbeat",
    "awsdms_apply_exceptions",
    "awsdms_status",
    "awsdms_suspended_tables",
    "awsdms_history",
    "awsdms_validation_failures_v1",
    "awsdms_validation_failures_v2",
    "awsdms_txn_state",
    "attrep_ddl_audit",
    "attrep_wal_heartbeat",
];

/// Whether the `pg_class` row `c` is another tool's table: one of [`PG_TOOL_TABLES`], one defined as
/// its tool makes it ([`pg_tool_table`]), or, where `listed`, one the project's
/// `migrate.exclude.tables` names. Each is told by its name or definition alone, never by what refers
/// to it, so that whether a table is the project's never changes with a publication or a view that
/// names it.
fn pg_tool_relation(c: &str, listed: bool) -> String {
    let tools = PG_TOOL_TABLES.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(", ");
    if !listed {
        return format!("(lower({c}.relname) in ({tools}) or {})", pg_tool_table(c));
    }
    // A relation's own name, or that of the partitioned table it is a partition of, at any depth. A
    // partition whose own name is listed and whose table's isn't is refused as a session opens
    // ([`crate::exclude::pg_partitions_left_out_alone`]), since a wipe empties a partitioned table and
    // a reset drops it, with every partition. A composite type shares the relations' names, and is none.
    let named = |oid: &str| crate::exclude::pg_named("tables", &format!("(select trn.nspname || '.' || trc.relname from pg_class trc join pg_namespace trn on trn.oid = trc.relnamespace where trc.oid = {oid})"));
    let (own, root) = (named(&format!("{c}.oid")), named(&format!("coalesce(pg_partition_root({c}.oid), {c}.oid)")));
    format!("(lower({c}.relname) in ({tools}) or {} or {c}.relkind <> 'c' and ({own} or {root}))", pg_tool_table(c))
}

/// Whether the `pg_class` row `c` is no history table, no table of another tool's
/// ([`pg_tool_relation`]), and comes with none: such a table's indexes, its sequences (`serial` or
/// identity) and its TOAST table go with it.
pub(crate) fn pg_not_history(c: &str) -> String {
    pg_not_history_of(c, true)
}

/// [`pg_not_history`], with the tables the project's `migrate.exclude` names counted as the
/// project's where not `listed`.
fn pg_not_history_of(c: &str, listed: bool) -> String {
    format!(
        "({} and not exists (select 1 from pg_depend hd join pg_class ht on ht.oid = hd.refobjid where hd.classid = 'pg_class'::regclass and hd.objid = {c}.oid and hd.refclassid = 'pg_class'::regclass and hd.deptype in ('a', 'i') and (lower(ht.relname) in ({}) or {}))
          and not {})",
        not_history(&format!("{c}.relname")),
        history_names(),
        pg_tool_relation("ht", listed),
        pg_tool_relation(c, listed)
    )
}

/// Whether the `pg_class` row `c` is a table another tool defines as it makes it, which no name
/// alone tells apart from an application's: Neon's `health_check` in `public`, where Neon's
/// `neon_migration` schema is beside it.
fn pg_tool_table(c: &str) -> String {
    let columns = format!("(select string_agg(a.attname || ' ' || format_type(a.atttypid, a.atttypmod), ', ' order by a.attnum) from pg_attribute a where a.attrelid = {c}.oid and a.attnum > 0 and not a.attisdropped)");
    format!(
        "({c}.relkind = 'r' and {c}.relname = 'health_check' and {columns} = 'id integer, updated_at timestamp with time zone' and exists (select 1 from pg_namespace tpn where tpn.oid = {c}.relnamespace and tpn.nspname = 'public')
          and exists (select 1 from pg_class tm join pg_namespace tmn on tmn.oid = tm.relnamespace where tmn.nspname = 'neon_migration' and tm.relname = 'migration_id'))"
    )
}

/// The schemas another tool keeps for itself in a Postgres database, as a condition on the schema's
/// name, `n.nspname`, which [`user_ns`] leaves out with all they hold: Hasura's `hdb_catalog` (and
/// `hdb_views`, which Hasura 1 kept), Neon's `neon_migration` and the `neon` schema of its extension,
/// Bucardo's `bucardo`, a Slony cluster's `_<cluster>`, and Zero's: its app's schema, each shard's
/// `<app>_<n>`, and the shard's `/cdc` and `/cvr`. Each but Hasura's is told by what it holds, since
/// a project may name a schema of its own so. So is every schema the project's `migrate.exclude.schemas`
/// names. The schemas are found once, in a subquery of their
/// own, which a read hashes rather than run for each row it reads.
macro_rules! pg_tool_schema {
    () => {
        "(n.nspname in (select tsch.nspname from pg_namespace tsch where tsch.nspname in ('hdb_catalog', 'hdb_views')
          or tsch.nspname = 'neon_migration' and exists (select 1 from pg_class tc where tc.relnamespace = tsch.oid and tc.relname = 'migration_id')
          or tsch.nspname = 'neon' and exists (select 1 from pg_extension tx where tx.extnamespace = tsch.oid and tx.extname = 'neon')
          or tsch.nspname = 'bucardo' and exists (select 1 from pg_class tc where tc.relnamespace = tsch.oid and tc.relname = 'bucardo_delta_names')
          or exists (select 1 from pg_class tc where tc.relnamespace = tsch.oid and tc.relname = 'sl_node') and exists (select 1 from pg_class tc where tc.relnamespace = tsch.oid and tc.relname = 'sl_log_1')
          or exists (select 1 from pg_class tc where tc.relnamespace = tsch.oid and tc.relname = 'shardConfig') and exists (select 1 from pg_class tc where tc.relnamespace = tsch.oid and tc.relname = 'replicas')
          or exists (select 1 from pg_namespace tz where tsch.nspname in (tz.nspname || '/cdc', tz.nspname || '/cvr')
            and exists (select 1 from pg_class tc where tc.relnamespace = tz.oid and tc.relname = 'shardConfig') and exists (select 1 from pg_class tc where tc.relnamespace = tz.oid and tc.relname = 'replicas'))
          or exists (select 1 from pg_class tc where tc.relnamespace = tsch.oid and tc.relname = 'permissions') and exists (select 1 from pg_proc tp where tp.pronamespace = tsch.oid and tp.proname = 'set_permissions_hash'))"
    };
}

/// Whether the schema named by `nspname`, an expression, is another tool's ([`pg_tool_schema`]).
pub(crate) fn pg_tool_schema(nspname: &str) -> String {
    // The text leaves its parenthesis open, for the project's own schemas to come after.
    let tools = pg_tool_schema!().replace("n.nspname", nspname);
    format!("{tools} or {})", crate::exclude::pg_named("schemas", nspname))
}

/// Whether the `pg_class` row `c`, in the schema `n` (its `pg_namespace` row), is a relation every
/// comparison leaves out: in a schema another tool keeps, or a history table or another tool's table
/// ([`pg_not_history`]) in any other schema of the database's.
pub(crate) fn pg_left_out_relation(c: &str, n: &str) -> String {
    format!(
        "({c}.relkind in ('r', 'p', 'v', 'm', 'S', 'f') and ({} or ({} and not {})))",
        pg_tool_schema(&format!("{n}.nspname")),
        pg_user_ns(&format!("{n}.nspname")),
        pg_not_history(c)
    )
}

/// Whether the trigger `tg` (a `pg_trigger` row), on a table of the project's, is another tool's: one
/// that runs a function in another tool's schema (Hasura's `notify_hasura_…`, Bucardo's, a Slony
/// cluster's), Londiste's `_londiste_…`, which runs a function of PgQ's extension, or one the
/// project's `migrate.exclude.triggers` names.
pub(crate) fn pg_tool_trigger(tg: &str) -> String {
    format!(
        "(exists (select 1 from pg_proc tp join pg_namespace tf on tf.oid = tp.pronamespace where tp.oid = {tg}.tgfoid and ({}
           or {tg}.tgname like '\\_londiste\\_%' and exists (select 1 from pg_depend te join pg_extension tx on tx.oid = te.refobjid where te.classid = 'pg_proc'::regclass and te.objid = tp.oid and te.deptype = 'e' and tx.extname = 'pgq')))
         or {})",
        pg_tool_schema("tf.nspname"),
        // A partition's copy of a trigger takes its name, and goes with the trigger it was copied
        // from, on whichever table that was made.
        crate::exclude::pg_named(
            "triggers",
            &format!(
                "(select trn.nspname || '.' || trc.relname from pg_class trc join pg_namespace trn on trn.oid = trc.relnamespace
                  where trc.oid = (with recursive up (parent, rel) as (select {tg}.tgparentid, {tg}.tgrelid union all select tu.tgparentid, tu.tgrelid from pg_trigger tu join up on tu.oid = up.parent) select rel from up where parent = 0)) || '.' || {tg}.tgname"
            )
        )
    )
}

/// Whether the `pg_class` row `c`, in the schema `n` (its `pg_namespace` row), is a relation of the
/// project's as a publication lists it: in no schema another tool keeps, and no history table or
/// another tool's table ([`pg_not_history`]). A publication's table list is read through this.
pub(crate) fn pg_published(c: &str, n: &str) -> String {
    format!("({} and {})", pg_user_ns(&format!("{n}.nspname")), pg_not_history(c))
}

/// Whether the publication `p` (a `pg_publication` row) is another tool's: Zero's, by its name
/// ([`zero_publication`]). What a publication covers never makes it a tool's, so that one the project
/// declares stays its own whatever a tool adds to it; one that lists another tool's table or covers
/// its schema is refused by init instead.
pub(crate) fn pg_tool_publication(p: &str) -> String {
    format!("({} or {})", zero_publication(p), crate::exclude::pg_named("publications", &format!("{p}.pubname")))
}

/// Whether the publication `p` (a `pg_publication` row) is one of Zero's: `_<app>_metadata_<n>` or
/// `_<app>_public_<n>`, beside its shard's schema `<app>_<n>`.
fn zero_publication(p: &str) -> String {
    format!(
        "exists (select 1 from pg_namespace tz where {p}.pubname in ('_' || regexp_replace(tz.nspname, '_([0-9]+)$', '_metadata_\\1'), '_' || regexp_replace(tz.nspname, '_([0-9]+)$', '_public_\\1'))
            and exists (select 1 from pg_class tc where tc.relnamespace = tz.oid and tc.relname = 'shardConfig') and exists (select 1 from pg_class tc where tc.relnamespace = tz.oid and tc.relname = 'replicas'))"
    )
}

/// The event-trigger functions AWS DMS and Qlik Replicate make, each of its own name, in the schema
/// the task names (`public` by default), to capture DDL; neither removes them.
const PG_TOOL_DDL_FUNCTIONS: &str = "('awsdms_intercept_ddl', 'attrep_intercept_ddl')";

/// Whether the routine `p` (a `pg_proc` row) is another tool's: one of [`PG_TOOL_DDL_FUNCTIONS`],
/// returning `event_trigger`, or one the project's `migrate.exclude.functions` or `.procedures` names,
/// every overload of it.
pub(crate) fn pg_tool_function(p: &str) -> String {
    let name = format!("((select trn.nspname from pg_namespace trn where trn.oid = {p}.pronamespace) || '.' || {p}.proname)");
    format!(
        "({p}.proname in {PG_TOOL_DDL_FUNCTIONS} and {p}.prorettype = 'event_trigger'::regtype or {p}.prokind <> 'p' and {} or {p}.prokind = 'p' and {})",
        crate::exclude::pg_named("functions", &name),
        crate::exclude::pg_named("procedures", &name)
    )
}

/// Whether the event trigger `et` (a `pg_event_trigger` row) is another tool's: one that runs a
/// function in another tool's schema (Zero's `<app>_ddl_start_<n>` and `_end_<n>`), or one of
/// [`PG_TOOL_DDL_FUNCTIONS`] under its own name.
pub(crate) fn pg_tool_event_trigger(et: &str) -> String {
    format!(
        "(exists (select 1 from pg_proc tp join pg_namespace tf on tf.oid = tp.pronamespace where tp.oid = {et}.evtfoid and ({} or {et}.evtname = tp.proname and {})) or {})",
        pg_tool_schema("tf.nspname"),
        pg_tool_function("tp"),
        crate::exclude::pg_named("event_triggers", &format!("{et}.evtname"))
    )
}

/// Whether the schema `n` (a `pg_namespace` row) is no history table's own: one, `public` aside,
/// that holds a history table or another tool's ([`pg_not_history`]) and nothing else of its own (Drizzle Kit's `drizzle`, Atlas's
/// `atlas_schema_revisions`) is left out with it. What comes with another object (a table's row type,
/// index or sequence) or an extension made is not the schema's own.
pub(crate) fn pg_not_history_schema(n: &str) -> String {
    format!(
        "not ({n}.nspname <> 'public' and exists (select 1 from pg_class hc where hc.relnamespace = {n}.oid and hc.relkind = 'r' and not {kept})
          and not exists (select 1 from pg_depend hd where hd.refclassid = 'pg_namespace'::regclass and hd.refobjid = {n}.oid and hd.deptype = 'n'
            and not exists (select 1 from pg_depend ho where ho.classid = hd.classid and ho.objid = hd.objid and ho.deptype in ('e', 'a', 'i'))
            and not (hd.classid = 'pg_class'::regclass and hd.objid in (select hc.oid from pg_class hc where not {kept}))
            and not (hd.classid = 'pg_proc'::regclass and hd.objid in (select tp.oid from pg_proc tp where {})))
          and not exists (select 1 from pg_class hc where hc.relnamespace = {n}.oid and hc.relkind in ('r', 'p', 'v', 'm', 'f', 'S', 'c') and {kept}))",
        pg_tool_function("tp"),
        // The tables the project's list names leave their schema the project's: it names a schema
        // to leave out under `schemas`.
        kept = pg_not_history_of("hc", false)
    )
}

/// The schemas of the project's, but `public` and a platform's, that hold a relation or a routine
/// every comparison leaves out: a reset would drop each as one of the project's, which Postgres refuses while it holds
/// them, and the migrations make it again, which it refuses while it stands.
#[cfg(feature = "cli")]
pub(crate) async fn pg_schemas_holding_left_out(db: &mut Db) -> Result<Vec<String>, Error> {
    if db.dialect() != Dialect::Postgres {
        return Ok(Vec::new());
    }
    let user_ns = user_ns();
    let rows = db
        .rows(&format!(
            "select format('%I', n.nspname) as name from pg_namespace n where {user_ns} and n.nspname <> 'public' and {} and {} and {}
              and (exists (select 1 from pg_class lc where lc.relnamespace = n.oid and lc.relkind in ('r', 'p', 'v', 'm', 'S', 'f') and not {})
                or exists (select 1 from pg_proc lp where lp.pronamespace = n.oid and {} and not exists (select 1 from pg_depend le where le.classid = 'pg_proc'::regclass and le.objid = lp.oid and le.deptype = 'e')))
            order by 1",
            not_extension("pg_namespace", "n"),
            // As a reset plans its drops: a platform's schema is none of the project's.
            not_platform_schema("n"),
            pg_not_history_schema("n"),
            pg_not_history("lc"),
            pg_tool_function("lp")
        ))
        .await?;
    Ok(rows.iter().map(|r| r.text("name").to_string()).collect())
}

/// A condition on a `sqlite_schema` or `pragma_table_list` row's `name` that holds for every object
/// but those a libSQL vector index keeps for itself: `<index>_shadow`, the table the index is kept in,
/// with its index `<index>_shadow_idx`, and `libsql_vector_meta_shadow`, every vector index's
/// settings, which outlives the last of them. They are libSQL's, as a virtual table's own tables are
/// SQLite's: a direct write breaks the index. Each is known by the index whose definition calls
/// `libsql_vector_idx`, or by libSQL's own definition of the settings table, never by a name alone,
/// so a table of the user's named `x_shadow` is read as any other.
pub const NOT_LIBSQL_VECTOR_OWN: &str = "name not in (\
select v.name || '_shadow' from sqlite_schema v where v.type = 'index' and v.sql like '%libsql_vector_idx%' \
union all select v.name || '_shadow_idx' from sqlite_schema v where v.type = 'index' and v.sql like '%libsql_vector_idx%' \
union all select m.name from sqlite_schema m where m.name = 'libsql_vector_meta_shadow' and m.sql = 'CREATE TABLE libsql_vector_meta_shadow ( name TEXT PRIMARY KEY, metadata BLOB ) WITHOUT ROWID')";

/// Whether the stored `create table` statement in `sql` defines its table exactly as `definition`, a
/// parenthesized column list and what follows it, written with no spacing: how a table SQLite keeps as
/// written is told by its definition, whatever its name (which may hold a parenthesis of its own) and
/// however it was laid out.
fn sqlite_defined_as(sql: &str, definition: &str) -> String {
    format!("substr(replace(replace(replace(replace({sql}, ' ', ''), char(9), ''), char(10), ''), char(13), ''), -{}) = '{definition}'", definition.len())
}

/// Whether a SQLite file is one Cloudflare's runtime keeps, a D1 database's or a Durable Object's:
/// it holds `_cf_METADATA` or `_cf_KV` defined exactly as workerd defines them. Only there is `_cf_`
/// Cloudflare's prefix, which the runtime refuses a statement of the project's to make a name with;
/// in any other file a table named so is the project's.
fn cloudflare_file() -> String {
    format!(
        "exists (select 1 from sqlite_schema cf where cf.type = 'table' and (cf.name = '_cf_METADATA' and {} or cf.name = '_cf_KV' and {}))",
        sqlite_defined_as("cf.sql", "(keyINTEGERPRIMARYKEY,valueBLOB)"),
        sqlite_defined_as("cf.sql", "(keyTEXTPRIMARYKEY,valueBLOB)WITHOUTROWID")
    )
}

/// The names of the SQLite tables that are Wrangler's history of a D1 database's migrations, left out
/// as another migration tool's history is: each defined exactly as Wrangler defines it, and named
/// `d1_migrations`, Wrangler's default, or in a file of Cloudflare's runtime under any name, which a
/// project's `migrations_table` may give it. In another file, a table so defined and named otherwise
/// is the project's.
fn wrangler_history() -> String {
    format!(
        "select w.name from sqlite_schema w where w.type = 'table' and {} and (w.name = 'd1_migrations' or {})",
        sqlite_defined_as("w.sql", "(idINTEGERPRIMARYKEYAUTOINCREMENT,nameTEXTUNIQUE,applied_atTIMESTAMPDEFAULTCURRENT_TIMESTAMPNOTNULL)"),
        cloudflare_file()
    )
}

/// The tables a tool other than a migration tool makes in every SQLite database it works on, each
/// known by a name no table of an application's takes: Litestream's, which it writes to as it
/// replicates the file.
const SQLITE_TOOL_TABLES: &[&str] = &["_litestream_seq", "_litestream_lock"];

/// Whether `tbl` names a table the project's list names, or a table SQLite keeps for one of those
/// that is a virtual table (FTS5's `<table>_data`, `_idx` and the rest), which goes with it: SQLite
/// reads a shadow table's own as the name up to its last `_`.
fn sqlite_listed(tbl: &str, tables: &[String]) -> String {
    if tables.is_empty() {
        return "false".into();
    }
    format!(
        "({} or {tbl} in (select st.name from pragma_table_list st where st.type = 'shadow' and exists (select 1 from sqlite_schema vt where vt.type = 'table' and vt.sql like 'create virtual table%' and {}
           and substr(st.name, 1, length(vt.name) + 1) = vt.name || '_' and instr(substr(st.name, length(vt.name) + 2), '_') = 0)))",
        crate::exclude::named(tbl, tables),
        crate::exclude::named("vt.name", tables)
    )
}

/// A condition on a `sqlite_schema` or `pragma_table_list` row, whose own name is in `name` and its
/// table's in `tbl`, that holds for every object of the project's and for none that SQLite, a
/// platform or another tool keeps for itself: SQLite's own (`sqlite_` and anything after it, in any
/// case, which SQLite refuses to make), Cloudflare's in a file of its runtime (`_cf_`, in any case),
/// Turso's engine's, a libSQL vector index's, Litestream's, a history table and what comes with it,
/// Wrangler's among them, and the tables the project's `migrate.exclude` names, with all on them
/// ([`sqlite_listed`]). Every catalog, diff, dump and wipe of a SQLite database reads its objects
/// through this one condition. In a pattern `_` stands for any character, so each prefix is matched
/// with it escaped: a table of the project's named `sqlites` is its own.
pub(crate) fn sqlite_project(tbl: &str) -> String {
    let exclude = crate::exclude::current();
    let tools = SQLITE_TOOL_TABLES.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(", ");
    format!(
        r"name not like 'sqlite\_%' escape '\' and {tbl} not like 'sqlite\_%' escape '\' and not (({tbl} like '\_cf\_%' escape '\' or name like '\_cf\_%' escape '\') and {}) and name {NOT_TURSO_OWN} and {tbl} {NOT_TURSO_OWN} and lower({tbl}) not in ({tools}) and {} and {tbl} not in ({}) and {NOT_LIBSQL_VECTOR_OWN} and not {}",
        cloudflare_file(),
        not_history(tbl),
        wrangler_history(),
        sqlite_listed(tbl, &exclude.tables)
    )
}

/// What follows a column of names to hold for every name but those Turso's engine keeps for itself:
/// `__turso_internal_` and anything after it, in any case, the prefix the engine reserves beside
/// `sqlite_`. The engine writes its own tables into the file's `sqlite_schema` as ordinary ones, one
/// for each `AUTOINCREMENT` table's sequence among them, and refuses a `create` or `drop` of any of
/// them, so they are never the project's: no catalog, diff, dump or wipe reads them.
pub const NOT_TURSO_OWN: &str = r"not like '\_\_turso\_internal\_%' escape '\'";

/// A condition on a `sqlite_schema` row that holds for every one but an index of Turso's engine's
/// own, which holds another index's data, as Turso's engine writes one: `CREATE INDEX IF NOT EXISTS
/// <name> ON <table> USING backing_btree (…)`. A vector index keeps two, named after it, on its
/// table (`<name>_inverted_index`, `<name>_stats`), which go with it.
pub const NOT_TURSO_STORAGE: &str = r"not (type = 'index' and coalesce(sql, '') like 'CREATE INDEX IF NOT EXISTS % USING backing\_btree (%' escape '\')";

/// The table Turso's engine keeps an `AUTOINCREMENT` table's sequence in: this, then the table's name
/// in lowercase.
const TURSO_SEQUENCE: &str = "__turso_internal_seq___turso_internal_autoincrement_";

/// The statements that keep a file Turso's engine has written as that engine would keep it after a
/// change to its tables: one sequence table for each `AUTOINCREMENT` table, named after it. The
/// engine drops and renames the sequence with its table, while SQLite, which Reylo changes the file
/// with, leaves it under the old name. So a sequence whose table is gone, dropped or renamed, is
/// dropped, and a table without one, renamed or made by Reylo, is given one as the engine makes it,
/// unadvanced. Only a table defined exactly as the engine defines a sequence is one: another of
/// that name is never dropped or emptied. The counter itself is `sqlite_sequence`'s, which SQLite keeps as the engine does: the
/// engine reads it there, and copies it into each sequence when the file moves to its MVCC journal,
/// which refuses an insert into a table with no sequence. With `restart`, every sequence is also put
/// back to its first value, as a wipe empties `sqlite_sequence`, but one of a table not the project's. Only for a file the engine has
/// written (`turso`): any other gets none of its tables.
pub async fn turso_sequences(db: &mut Db, turso: bool, restart: bool) -> Result<String, Error> {
    if db.dialect() != Dialect::Sqlite || !turso {
        return Ok(String::new());
    }
    let tables = db.rows("select name, sql from sqlite_schema where type = 'table'").await?;
    let starts = |name: &str, prefix: &str| name.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix));
    let owned: BTreeSet<String> = tables
        .iter()
        .filter(|r| !starts(r.text("name"), "__turso_internal_") && !starts(r.text("name"), "sqlite_"))
        .filter(|r| tokenize(r.text("sql"), Dialect::Sqlite).iter().any(|t| t.kind == TokenKind::Word && t.text.eq_ignore_ascii_case("autoincrement")))
        .map(|r| format!("{TURSO_SEQUENCE}{}", r.text("name").to_ascii_lowercase()))
        .collect();
    let quoted = |name: &str| format!("\"{}\"", name.replace('"', "\"\""));
    // As the engine writes it, so that its own `sqlite_schema` row reads the same, and the one table
    // so named that is the engine's: any other is left alone.
    let definition = |name: &str| format!("CREATE TABLE {}(value INTEGER PRIMARY KEY,is_called INTEGER,start INTEGER,inc INTEGER,min INTEGER,max INTEGER,cycle INTEGER)", quoted(name));
    let first = |name: &str| format!("insert into {} values (1, 0, 1, 1, 1, 9223372036854775807, 0);", quoted(name));
    // A wipe restarts the sequences of the tables it empties, the project's, and no other's.
    let emptied: BTreeSet<String> = if restart {
        db.rows(&format!("select name from sqlite_schema where type = 'table' and {}", sqlite_project("tbl_name"))).await?.iter().map(|r| r.text("name").to_ascii_lowercase()).collect()
    } else {
        BTreeSet::new()
    };
    let mut sql = String::new();
    let mut taken = BTreeSet::new();
    for r in tables.iter().filter(|r| starts(r.text("name"), TURSO_SEQUENCE)) {
        let name = r.text("name");
        let owner = owned.contains(&name.to_ascii_lowercase());
        taken.insert(name.to_ascii_lowercase());
        if r.text("sql") != definition(name) {
            continue;
        }
        if !owner {
            sql.push_str(&format!("drop table {};", quoted(name)));
        } else if emptied.contains(&name[TURSO_SEQUENCE.len()..].to_ascii_lowercase()) {
            sql.push_str(&format!("delete from {};{}", quoted(name), first(name)));
        }
    }
    for name in owned.difference(&taken) {
        sql.push_str(&format!("{};{}", definition(name), first(name)));
    }
    Ok(sql)
}

/// Whether a SQLite file holds a table of Turso's engine, which only the engine writes.
pub async fn holds_turso_tables(db: &mut Db) -> Result<bool, Error> {
    if db.dialect() != Dialect::Sqlite {
        return Ok(false);
    }
    Ok(!db.rows(&format!("select 1 from sqlite_schema where not (name {NOT_TURSO_OWN}) limit 1")).await?.is_empty())
}

/// Runs `turso_sequences`' statements on a file the engine has written (`turso`), where there are
/// any.
pub async fn keep_turso_sequences_as(db: &mut Db, turso: bool) -> Result<(), Error> {
    let sql = turso_sequences(db, turso, false).await?;
    if !sql.is_empty() {
        db.script(&sql).await?;
    }
    Ok(())
}

/// `keep_turso_sequences_as`, on a file that holds a table of the engine's.
pub async fn keep_turso_sequences(db: &mut Db) -> Result<(), Error> {
    let turso = holds_turso_tables(db).await?;
    keep_turso_sequences_as(db, turso).await
}

/// The database's schema as sorted lines.
pub async fn catalog(db: &mut Db) -> Result<Vec<String>, Error> {
    let lines = match db.dialect() {
        Dialect::Postgres => postgres(db).await?,
        Dialect::Mysql => mysql(db).await?,
        Dialect::Sqlite => sqlite(db).await?,
        Dialect::Sqlserver => sqlserver(db).await?,
    };
    Ok(lines.into_iter().collect::<BTreeSet<_>>().into_iter().collect())
}

/// The child tables the lines hold (a partition, or a table that inherits another, as TimescaleDB's
/// chunks do), each with its parent, where the parent is a table the lines hold too.
fn children(lines: &[String]) -> Vec<(String, String)> {
    let tables: BTreeSet<&str> = lines.iter().filter_map(|l| l.strip_prefix("table ")).map(name_at).collect();
    lines
        .iter()
        .filter_map(|l| l.strip_prefix("table "))
        .filter_map(|l| {
            let name = name_at(l);
            let tail = &l[name.len()..];
            // MySQL's line goes on to its engine and options, whose words are no clause of it.
            if tail.starts_with(" engine=") {
                return None;
            }
            let parent = tail.split_once(" partition of ").or_else(|| tail.split_once(" inherits ")).map(|(_, rest)| name_at(rest))?;
            tables.contains(parent).then(|| (name.to_string(), parent.to_string()))
        })
        .collect()
}

/// Whether the line is one of the tables `names` names: the table, its columns, and what is on it.
pub fn of_any(line: &str, names: &BTreeSet<String>) -> bool {
    names.iter().any(|name| of_table(line, name))
}

/// The names of the child tables the lines hold, as [`children`] finds them.
pub fn child_tables(lines: &[String]) -> BTreeSet<String> {
    children(lines).into_iter().map(|(name, _)| name).collect()
}

/// The qualified name `text` opens with, as `format('%I.%I')` writes it: quoted parts keep their
/// spaces, and a comma outside quotes ends it, as in a list of the tables a child inherits from.
pub(crate) fn name_at(text: &str) -> &str {
    let mut quoted = false;
    for (k, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ' ' | ',' if !quoted => return &text[..k],
            _ => {}
        }
    }
    text
}

/// What follows the first `word` in `text` that is outside quotes: the table an index, trigger or
/// rule is on, in the server's own text of it.
fn after_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let mut quoted = false;
    for (k, c) in text.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ' ' if !quoted && text[k..].starts_with(word) => return Some(&text[k + word.len()..]),
            _ => {}
        }
    }
    None
}

/// Whether the line is one of the table `name`'s: the table, its columns, and what is on it. Read
/// from where each kind of line names its table, so that a view or function that mentions the table,
/// a key that references it, or a schema that shares its name is none of its own.
fn of_table(line: &str, name: &str) -> bool {
    let Some((kind, rest)) = line.split_once(' ') else { return false };
    let first = name_at(rest);
    let column = first.strip_prefix(name).is_some_and(|tail| tail.starts_with('.'));
    match kind {
        // A foreign key's copy for each partition of the table it references is that partition's,
        // which it comes and goes with: `constraint <table> <key> for <partition> …`.
        "constraint" => first == name || after_word(rest, " for ").is_some_and(|on| name_at(on) == name),
        // A MySQL partition's own options, and its subpartitions': `partition options
        // <table>.<partition> …` and `subpartition options <table>.<partition>.<subpartition> …`.
        "partition" | "subpartition" => rest.strip_prefix("options ").is_some_and(|on| name_at(on).strip_prefix(name).is_some_and(|tail| tail.is_empty() || tail.starts_with('.'))),
        "table" | "policy" | "replica" | "owner" => first == name,
        "column" => column,
        "grant" | "comment" => first == name || column,
        "index" | "trigger" => after_word(rest, " ON ").is_some_and(|on| name_at(on.strip_prefix("ONLY ").unwrap_or(on)) == name),
        "rule" => after_word(rest, " TO ").is_some_and(|on| name_at(on) == name),
        _ => false,
    }
}

/// `live` without the partitions (and inheriting children) of a table `reference` has too that
/// `reference` lacks: children made at run time (pg_partman's, TimescaleDB's chunks) are data, not
/// schema. A child `reference` has is compared as any table, missing or changed.
pub fn without_extra_children(live: &[String], reference: &[String]) -> Vec<String> {
    // A default privilege the reference doesn't have is the environment's (a platform sets its own
    // as it makes a database), as Reylo copies it into every shadow: only one a migration made and
    // the live database lacks is a difference.
    let live: Vec<String> = live.iter().filter(|l| !l.starts_with(DEFAULT_PRIVILEGES) || reference.contains(l)).cloned().collect();
    // So are the privileges on what an extension made that the reference doesn't have: an
    // extension the environment provides is copied into a shadow as it is made, without them.
    let live: Vec<String> = live.into_iter().filter(|l| !l.starts_with(EXTENSION_GRANT) || reference.contains(l)).collect();
    // So is an SQLite file's `user_version` or `application_id` the reference doesn't set: an app
    // may keep its own there.
    let pragma = |l: &str| l.strip_prefix("pragma ").and_then(|r| r.split(' ').next()).map(String::from);
    let declared: BTreeSet<String> = reference.iter().filter_map(|l| pragma(l)).collect();
    let live: Vec<String> = live.into_iter().filter(|l| pragma(l).is_none_or(|p| declared.contains(&p))).collect();
    // So is an extension the reference has none of: a live database's extensions are never
    // dropped, and a shadow leaves out one the project's files no longer create in a schema they do.
    let extension = |l: &str| l.strip_prefix("extension ").and_then(|r| r.split(' ').next()).map(String::from);
    let theirs_extensions: BTreeSet<String> = reference.iter().filter_map(|l| extension(l)).collect();
    let live: Vec<String> = live.into_iter().filter(|l| extension(l).is_none_or(|e| theirs_extensions.contains(&e))).collect();
    let live = &live[..];
    let theirs: BTreeSet<String> = children(reference).into_iter().map(|(name, _)| name).collect();
    let parents: BTreeSet<&str> = reference.iter().filter_map(|l| l.strip_prefix("table ")).map(name_at).collect();
    // A partition of a partition made at run time is made at run time too, as far down as they go.
    let mine = children(live);
    let mut extra: Vec<String> = Vec::new();
    loop {
        let more: Vec<String> = mine.iter().filter(|(name, parent)| !theirs.contains(name) && !parents.contains(name.as_str()) && !extra.contains(name) && (parents.contains(parent.as_str()) || extra.contains(parent))).map(|(name, _)| name.clone()).collect();
        if more.is_empty() {
            break;
        }
        extra.extend(more);
    }
    if extra.is_empty() {
        return live.to_vec();
    }
    live.iter().filter(|l| !extra.iter().any(|name| of_table(l, name))).cloned().collect()
}

/// `lines` without any partition or inheriting child, which the fingerprint leaves out: one may have
/// been made at run time, as data, and only a replay can tell. Default privileges are left out of
/// it too, and so are the privileges on what an extension made: one may be the environment's,
/// which only a replay against the migrations can tell.
pub fn without_children(lines: &[String]) -> Vec<String> {
    let kids: Vec<String> = children(lines).into_iter().map(|(name, _)| name).collect();
    lines.iter().filter(|l| !l.starts_with(DEFAULT_PRIVILEGES) && !l.starts_with(EXTENSION_GRANT) && !kids.iter().any(|name| of_table(l, name))).cloned().collect()
}

/// How a default privilege's line begins: the statement that makes it, without its `alter`.
pub(crate) const DEFAULT_PRIVILEGES: &str = "default privileges ";
/// How a line of the privileges on what an extension made begins.
pub(crate) const EXTENSION_GRANT: &str = "extension grant ";

/// `lines` without comments. A migration writes a comment, and two replays compare theirs, but a
/// live database's is never compared: one added in a dashboard changes nothing the app runs on, so
/// it is no drift and stops no deploy.
pub fn without_comments(lines: &[String]) -> Vec<String> {
    lines.iter().filter(|l| !l.starts_with("comment ")).cloned().collect()
}

/// `reference` without the partitions (and inheriting children) `live` lacks: one dropped at run
/// time, as a retention job drops the oldest, is data, as one made at run time is.
pub fn without_missing_children(reference: &[String], live: &[String]) -> Vec<String> {
    let tables: BTreeSet<&str> = live.iter().filter_map(|l| l.strip_prefix("table ")).map(name_at).collect();
    let gone: Vec<String> = children(reference).into_iter().filter(|(name, _)| !tables.contains(name.as_str())).map(|(name, _)| name).collect();
    reference.iter().filter(|l| !gone.iter().any(|name| of_table(l, name))).cloned().collect()
}

/// A live database's catalog and `reference`, what files make, each as the other is compared with:
/// with what is data aside on both sides, the children one has and the other lacks (made or
/// dropped at run time), and comments. Every comparison of a live database with what its files make
/// reads it through this, so that each command holds a database to one rule.
pub fn comparable(live: &[String], reference: &[String]) -> (Vec<String>, Vec<String>) {
    let (live, reference) = grants_comparable(live, reference);
    let reference = without_missing_children(&reference, &live);
    (without_comments(&without_extra_children(&live, &reference)), without_comments(&reference))
}

/// Whether the live database has what `reference` lists, as [`comparable`] reads them.
pub fn same_schema(live: &[String], reference: &[String]) -> bool {
    let (live, reference) = comparable(live, reference);
    live == reference
}

/// The line of a MySQL catalog read by an account that may not read the privilege tables.
pub(crate) const GRANTS_UNREAD: &str = "grants unread";

/// `a` and `b` without their grants where either's went unread: neither is compared then.
fn grants_comparable(a: &[String], b: &[String]) -> (Vec<String>, Vec<String>) {
    let unread = a.iter().chain(b).any(|l| l == GRANTS_UNREAD);
    let keep = |lines: &[String]| lines.iter().filter(|l| !unread || !(l.starts_with("grant ") || *l == GRANTS_UNREAD)).cloned().collect::<Vec<_>>();
    (keep(a), keep(b))
}

/// The lines only in `a`, and those only in `b`.
pub fn difference(a: &[String], b: &[String]) -> (Vec<String>, Vec<String>) {
    let (a, b) = grants_comparable(a, b);
    let (a, b) = (&a[..], &b[..]);
    let sa: BTreeSet<&String> = a.iter().collect();
    let sb: BTreeSet<&String> = b.iter().collect();
    (a.iter().filter(|l| !sb.contains(l)).cloned().collect(), b.iter().filter(|l| !sa.contains(l)).cloned().collect())
}

pub fn same(a: &[String], b: &[String]) -> bool {
    let (a, b) = grants_comparable(a, b);
    a == b
}

fn json(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// Postgres. Every query runs with an empty search_path, so every rendering names its schema.

/// The schemas of a Postgres database that no platform owns and no history table keeps, by name.
pub async fn user_schemas(db: &mut Db) -> Result<Vec<String>, Error> {
    let ns = user_ns();
    let rows = db.rows(&format!("select n.nspname as name from pg_namespace n where {ns} and {} and {} order by 1", not_platform_schema("n"), pg_not_history_schema("n"))).await?;
    Ok(rows.iter().map(|r| r.text("name").to_string()).collect())
}

/// The condition for a schema `n` that is no system's and no other tool's, by name.
pub(crate) fn user_ns() -> String {
    pg_user_ns("n.nspname")
}

/// [`user_ns`] of the schema `nspname` names, an expression: a temporary schema's objects are its
/// session's, and gone when it ends, so no fingerprint a run stores may hold them.
pub(crate) fn pg_user_ns(nspname: &str) -> String {
    format!(
        r"({nspname} not in ('pg_catalog', 'information_schema') and {nspname} not like 'pg\_toast%' and {nspname} not like 'pg\_temp%' and not {})",
        pg_tool_schema(nspname)
    )
}

/// Whether the statistics object `x` (a `pg_statistic_ext` row) is on a table every read keeps: on no
/// temporary table (one is made in the schema its name gives, the first of the search path unless it
/// names one, and goes with its table when the session ends), and on no relation every comparison
/// leaves out ([`pg_left_out_relation`]), which goes with all it carries, wherever that is.
pub(crate) fn on_a_kept_table(x: &str) -> String {
    format!("not exists (select 1 from pg_class xt join pg_namespace xn on xn.oid = xt.relnamespace where xt.oid = {x}.stxrelid and (xt.relpersistence = 't' or {}))", pg_left_out_relation("xt", "xn"))
}

/// The roles a hosting platform creates its own objects as: what they own is the platform's, never
/// compared (the comparison would report every platform upgrade as drift). Supabase's are the 21 its
/// own diff engine leaves out (pg-delta's `SUPABASE_SYSTEM_ROLES`); Neon's system role is
/// `cloud_admin`. A role that does not exist on the server owns nothing, so the list needs no
/// detection. Policies are never the platform's, and a trigger is when its function is.
pub const PLATFORM_ROLES: &[&str] = &[
    "anon",
    "authenticated",
    "authenticator",
    "cli_login_postgres",
    "dashboard_user",
    "pgbouncer",
    "pgsodium_keyholder",
    "pgsodium_keyiduser",
    "pgsodium_keymaker",
    "pgtle_admin",
    "service_role",
    "supabase_admin",
    "supabase_auth_admin",
    "supabase_etl_admin",
    "supabase_functions_admin",
    "supabase_privileged_role",
    "supabase_read_only_user",
    "supabase_realtime_admin",
    "supabase_replication_admin",
    "supabase_storage_admin",
    "supabase_superuser",
    "cloud_admin",
];

/// The schemas a hosting platform makes for itself, left out by name whoever owns them: Supabase's
/// are the 22 its own diff engine leaves out (pg-delta's `SUPABASE_SYSTEM_SCHEMAS`), some of which its
/// local stack gives the project's role (`_realtime`), so no owner tells them apart. What a project
/// makes in one is still judged by the rule for its kind: a policy or a trigger on `auth.users`, a
/// table its role owns, and an extension in `extensions`, a schema its role owns ([`in_project_schema`]).
pub const PLATFORM_SCHEMAS: &[&str] = &[
    "_analytics",
    "_realtime",
    "_supavisor",
    "auth",
    "cron",
    "etl",
    "extensions",
    "graphql",
    "graphql_public",
    "information_schema",
    "net",
    "pgbouncer",
    "pgmq",
    "pgmq_public",
    "pgsodium",
    "pgsodium_masks",
    "pgtle",
    "realtime",
    "storage",
    "supabase_functions",
    "supabase_migrations",
    "vault",
];

/// The publication Supabase makes, empty, in every database, for its Realtime service: the
/// platform's while it is as Supabase makes it ([`platform_publication_as_made`]), and made so in
/// every shadow. The tables a project adds to it (`alter publication supabase_realtime add table …`)
/// are the project's.
pub const PLATFORM_PUBLICATION: &str = "supabase_realtime";

/// The extensions a new Supabase database has in its `extensions` schema, which no project makes:
/// the platform's there, as the schema is.
pub const PLATFORM_EXTENSIONS: &[&str] = &["pg_stat_statements", "pgcrypto", "uuid-ossp"];

/// The roles Supabase's Data API connects as. A new Supabase database grants them `USAGE` on
/// `public`, as it does `postgres`, and every privilege on each table, sequence and function
/// `postgres` makes there, through `postgres`'s default privileges in `public`: the platform's,
/// where they are as it makes them. A project that changes them (`alter default privileges in
/// schema public revoke all on tables from anon`) makes its change, from there.
pub const PLATFORM_API_ROLES: &[&str] = &["anon", "authenticated", "service_role"];

/// The role Supabase's dashboard reads the database as, which it grants every privilege on what its
/// extensions made as it makes a project.
pub const PLATFORM_DASHBOARD_ROLE: &str = "dashboard_user";

/// The role whose default privileges in `public` grant the API's roles what it makes.
pub const PLATFORM_CREATOR: &str = "postgres";

/// Whether the publication `p` (a `pg_publication` row) is the platform's as it makes it: on a
/// platform's database, [`PLATFORM_PUBLICATION`] with no tables, every operation, and no option set.
/// `version` is the server's, whose columns for schemas (15), generated columns (18) and sequences (19) it reads.
pub(crate) fn platform_publication_as_made(p: &str, version: i64) -> String {
    let schemas = if version >= 150000 { format!(" and not exists (select 1 from pg_publication_namespace s where s.pnpubid = {p}.oid)") } else { String::new() };
    let generated = if version >= 180000 { format!(" and {p}.pubgencols <> 's'") } else { String::new() };
    let sequences = if version >= 190000 { format!(" and not {p}.puballsequences") } else { String::new() };
    format!(
        "({} and {p}.pubname = '{PLATFORM_PUBLICATION}' and not {p}.puballtables{sequences} and {p}.pubinsert and {p}.pubupdate and {p}.pubdelete and {p}.pubtruncate and not {p}.pubviaroot
           and not exists (select 1 from pg_publication_rel r where r.prpubid = {p}.oid){schemas}{generated})",
        platform_names()
    )
}

/// Whether the extension `x` (a `pg_extension` row) in the schema `n` is one a new Supabase database
/// has ([`PLATFORM_EXTENSIONS`]), where it has it.
pub(crate) fn platform_extension(x: &str, n: &str) -> String {
    let names = PLATFORM_EXTENSIONS.iter().map(|e| format!("'{e}'")).collect::<Vec<_>>().join(", ");
    format!("({} and {x}.extname in ({names}) and {n}.nspname = 'extensions')", platform_names())
}

/// The role a shadow database makes the platform's own objects as, where a superuser the connection
/// may not act as owns them on the target: one the shadows' server has, which the connection may
/// become, and which every comparison leaves out as it leaves out a platform's role. Reylo never
/// makes it; it owns nothing outside a shadow.
pub const SHADOW_PLATFORM_ROLE: &str = "reylo_platform";

/// Whether the role `owner` is no platform's: none of [`PLATFORM_ROLES`], not
/// [`SHADOW_PLATFORM_ROLE`], and no superuser the connected role may not act as. A hosting platform
/// keeps its superuser to itself and hands out a role that can't become it (Tiger Cloud's and Cloud
/// SQL's `postgres` and `cloudsqladmin`, RDS's `rdsadmin`, Neon's `cloud_admin`, Azure's
/// `azure_superuser`), so what that superuser owns is the platform's, with no list to keep; a
/// superuser connected may act as every role, so on a local server nothing is. A relation in a
/// schema of the project's is the project's whoever owns it ([`project_relation`]).
pub(crate) fn not_platform(owner: &str) -> String {
    format!("{} and not {}", not_named(owner), beyond_reach(owner))
}

/// A schema `alias` (a `pg_namespace` row) that is no platform's: none of [`PLATFORM_SCHEMAS`] on a
/// platform's database ([`platform_names`]), and owned by no platform's owner.
pub(crate) fn not_platform_schema(alias: &str) -> String {
    let names = PLATFORM_SCHEMAS.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", ");
    format!("({alias}.nspname <> all (array[{names}]) or not {}) and {}", platform_names(), not_platform_owned_schema(alias))
}

/// The setting that says whether the connected database is a platform's, `on` or `off`, which a
/// shadow is given from its target: its server may be another (`shadow_url`), which has none of the
/// platform's roles, and both sides of a comparison must read [`PLATFORM_SCHEMAS`] alike.
pub const PLATFORM_SCHEMAS_SETTING: &str = "reylo.platform_schemas";

/// Whether the connected database is a platform's, where [`PLATFORM_SCHEMAS`] are the platform's by
/// name: as [`PLATFORM_SCHEMAS_SETTING`] says where it is set, else where the server has Supabase's
/// administrator. On a server of no platform the names mean nothing: a project may make its own
/// `auth` or `storage`.
pub(crate) fn platform_names() -> String {
    format!("(coalesce(nullif(current_setting('{PLATFORM_SCHEMAS_SETTING}', true), ''), case when exists (select 1 from pg_roles where rolname = 'supabase_admin') then 'on' else 'off' end) = 'on')")
}

/// A schema `alias` that no platform's owner owns: `public` never is, which Postgres 14 and older made
/// the bootstrap superuser's in every database.
fn not_platform_owned_schema(alias: &str) -> String {
    format!("{} and ({alias}.nspname = 'public' or not {})", not_named(&format!("{alias}.nspowner")), beyond_reach(&format!("{alias}.nspowner")))
}

fn not_named(owner: &str) -> String {
    let roles = PLATFORM_ROLES.iter().chain([&SHADOW_PLATFORM_ROLE]).map(|r| format!("'{r}'")).collect::<Vec<_>>().join(", ");
    format!("pg_get_userbyid({owner}) <> all (array[{roles}])")
}

/// The kinds of `pg_class` row that are relations: tables, partitioned tables, views, materialized
/// views, sequences, foreign tables, and their indexes.
const RELATION_KINDS: &str = "('r', 'p', 'v', 'm', 'S', 'f', 'i', 'I')";

/// Whether the `pg_class` row `c`, in the schema `n` (its `pg_namespace` row), is no platform's: a
/// relation in a schema of the project's is the project's, whoever owns it, since a superuser out of
/// reach that made an application's tables makes them no platform's (the commands that replay or
/// plan refuse them instead, [`out_of_reach_relations`]); anything else is its owner's, as
/// [`not_platform`] says.
pub(crate) fn project_relation(c: &str, n: &str) -> String {
    format!("({} or ({c}.relkind in {RELATION_KINDS} and {}))", not_platform(&format!("{c}.relowner")), not_platform_schema(n))
}

/// The relations in a schema of the project's that a superuser the connected role may not act as
/// owns, each `(owner, kind, name, qualified)`: the kind as `alter` names it, the name as a person
/// reads it (schema-qualified outside `public`), and the name schema-qualified always, for a
/// statement run as another role, whose `search_path` may find another relation of that name first. No migration the role runs may change them, and no shadow it makes owns them as
/// they are owned here. A sequence a column owns, and an index, go with their table, whose new owner
/// takes them.
#[cfg(feature = "cli")]
pub(crate) async fn out_of_reach_relations(db: &mut Db) -> Result<Vec<(String, String, String, String)>, Error> {
    if db.dialect() != Dialect::Postgres {
        return Ok(vec![]);
    }
    let user_ns = user_ns();
    let rows = db
        .rows(&format!(
            "select pg_get_userbyid(c.relowner)::text as owner,
              case c.relkind when 'v' then 'view' when 'm' then 'materialized view' when 'S' then 'sequence' when 'f' then 'foreign table' else 'table' end as kind,
              case when n.nspname = 'public' then quote_ident(c.relname) else format('%I.%I', n.nspname, c.relname) end as name,
              format('%I.%I', n.nspname, c.relname) as qualified
            from pg_class c join pg_namespace n on n.oid = c.relnamespace
            where c.relkind in ('r', 'p', 'v', 'm', 'S', 'f') and {user_ns} and {} and {} and {} and {}
              and not exists (select 1 from pg_depend d where d.classid = 'pg_class'::regclass and d.objid = c.oid and d.refclassid = 'pg_class'::regclass and d.deptype in ('a', 'i'))
            order by 1, n.nspname <> 'public', 3",
            pg_not_history("c"),
            beyond_reach("c.relowner"),
            not_platform_schema("n"),
            not_extension("pg_class", "c")
        ))
        .await?;
    Ok(rows.iter().map(|r| (r.text("owner").to_string(), r.text("kind").to_string(), r.text("name").to_string(), r.text("qualified").to_string())).collect())
}

/// Whether `owner` is a superuser the connected role may not act as: may not `set role` to, which
/// Postgres 16 grants apart from membership, and before it, is no member of.
pub(crate) fn beyond_reach(owner: &str) -> String {
    format!("exists (select 1 from pg_roles su where su.oid = {owner} and su.rolsuper and not pg_has_role(current_user, su.oid, case when current_setting('server_version_num')::int >= 160000 then 'SET' else 'MEMBER' end))")
}

/// The roles whose objects are the platform's on the connected database, by name: [`PLATFORM_ROLES`]
/// and [`SHADOW_PLATFORM_ROLE`] that exist, and the superusers it may not act as.
pub(crate) async fn platform_owners(db: &mut Db) -> Result<Vec<String>, Error> {
    let rows = db.rows(&format!("select p.rolname as r from pg_roles p where not ({}) order by 1", not_platform("p.oid"))).await?;
    Ok(rows.iter().map(|r| r.text("r").to_string()).collect())
}

/// Whether the extension `x` (a `pg_extension` row) in the schema `n` (its `pg_namespace` row) is the
/// project's: one in a schema of the project's is, whoever owns it (Supabase makes the one its role
/// creates its administrator's, while those it made with the database are the role's), and one a
/// platform's owner owns is the platform's only in a schema of the platform's or in `pg_catalog`
/// (Azure's `pgaadauth`).
pub(crate) fn project_extension(x: &str, n: &str) -> String {
    // One in a schema the project's `migrate.exclude` names goes with it.
    format!("(({} or {}) and not {})", not_platform(&format!("{x}.extowner")), in_project_schema(n), crate::exclude::pg_named("schemas", &format!("{n}.nspname")))
}

/// Whether the schema `n` (a `pg_namespace` row) holds the project's extensions, by its owner alone:
/// Supabase's `extensions`, a platform's schema by name, is its role's and holds the extensions the
/// project enables. `pg_catalog` never is.
pub(crate) fn in_project_schema(n: &str) -> String {
    format!("({n}.nspname <> 'pg_catalog' and {})", not_platform_owned_schema(n))
}

/// Whether the object `alias` of the catalog `catalog` is no extension's member, and, for a routine or
/// an event trigger, no other tool's ([`pg_tool_function`], [`pg_tool_event_trigger`]): every read of
/// either goes through this.
pub(crate) fn not_extension(catalog: &str, alias: &str) -> String {
    let tool = match catalog {
        "pg_proc" => format!(" and not {}", pg_tool_function(alias)),
        "pg_event_trigger" => format!(" and not {}", pg_tool_event_trigger(alias)),
        _ => String::new(),
    };
    format!("not exists (select 1 from pg_depend e where e.classid = '{catalog}'::regclass and e.objid = {alias}.oid and e.deptype = 'e'){tool}")
}

/// What an extension made that has privileges (its routines, relations, schemas, types,
/// foreign-data wrappers, servers and languages, plpgsql's language among them), each with the
/// privileges it has and those it was made with (`pg_init_privs`), where they differ: what was
/// granted or revoked on it since. Each row: the extension (`ext`), `pg_identify_object`'s `type`
/// and `identity`, and its privileges as `json_build_array(have, made with)`, each a list of
/// `{grantee, privilege, grantable}` without its owner's. The platform's own are left out, and so is
/// what [`PLATFORM_DASHBOARD_ROLE`] holds on what a platform's extension made ([`platform_extension`]):
/// Supabase grants it everything in them as it makes a project, which no database made since has,
/// and no shadow may grant, since there those extensions are Supabase's administrator's. Its grant
/// on an extension the project made is the project's.
pub(crate) fn extension_member_privileges() -> String {
    let platforms = format!("({} and pg_get_userbyid(a.grantee) = '{PLATFORM_DASHBOARD_ROLE}')", platform_extension("x", "xn"));
    let kept = crate::exclude::pg_grantee_kept("a.grantee");
    let explode = |of: &str| {
        format!(
            "(select json_agg(json_build_object('grantee', case when a.grantee = 0 then 'public' else quote_ident(pg_get_userbyid(a.grantee)) end, 'privilege', a.privilege_type, 'grantable', a.is_grantable) order by a.grantee, a.privilege_type)
               from aclexplode(coalesce({of}, acldefault(m.kind, m.owner))) a where a.grantee <> m.owner and not {platforms} and {kept})"
        )
    };
    format!(
        "select ext, type, identity, format('%s', json_build_array(have, made)) as privileges from (
        select format('%I', x.extname) as ext, o.type, o.identity, {} as have, {} as made
        -- From each member to its catalog's row by oid: a join of every catalog to the members
        -- reads all of pg_class once for each of them.
        from pg_depend d
        join pg_extension x on x.oid = d.refobjid
        join pg_namespace xn on xn.oid = x.extnamespace
        cross join lateral (
          select 'pg_proc'::regclass as cls, p.oid, p.proacl as acl, p.proowner as owner, 'f'::\"char\" as kind from pg_proc p where d.classid = 'pg_proc'::regclass and p.oid = d.objid
          union all select 'pg_class'::regclass, c.oid, c.relacl, c.relowner, case when c.relkind = 'S' then 's' else 'r' end::\"char\" from pg_class c where d.classid = 'pg_class'::regclass and c.oid = d.objid and c.relkind in ('r', 'v', 'm', 'S', 'f', 'p')
          union all select 'pg_namespace'::regclass, n.oid, n.nspacl, n.nspowner, 'n' from pg_namespace n where d.classid = 'pg_namespace'::regclass and n.oid = d.objid
          union all select 'pg_type'::regclass, t.oid, t.typacl, t.typowner, 'T' from pg_type t where d.classid = 'pg_type'::regclass and t.oid = d.objid
          union all select 'pg_foreign_data_wrapper'::regclass, w.oid, w.fdwacl, w.fdwowner, 'F' from pg_foreign_data_wrapper w where d.classid = 'pg_foreign_data_wrapper'::regclass and w.oid = d.objid
          union all select 'pg_foreign_server'::regclass, v.oid, v.srvacl, v.srvowner, 'S' from pg_foreign_server v where d.classid = 'pg_foreign_server'::regclass and v.oid = d.objid
          union all select 'pg_language'::regclass, l.oid, l.lanacl, l.lanowner, 'l' from pg_language l where d.classid = 'pg_language'::regclass and l.oid = d.objid
        ) m
        left join pg_init_privs i on i.classoid = m.cls and i.objoid = m.oid and i.objsubid = 0
        , lateral pg_identify_object(m.cls, m.oid, 0) o
        where d.objsubid = 0 and d.deptype = 'e' and d.refclassid = 'pg_extension'::regclass and m.acl is distinct from i.initprivs and {}
        ) p where have::text is distinct from made::text
        order by type, identity",
        explode("m.acl"),
        explode("i.initprivs"),
        not_platform("m.owner")
    )
}

/// What a `grant` names an extension's member as, from `pg_identify_object`'s type.
pub(crate) fn privilege_target(kind: &str) -> &'static str {
    match kind {
        "function" | "procedure" | "aggregate" | "window function" => "routine",
        "sequence" => "sequence",
        "schema" => "schema",
        "type" | "composite type" | "domain" | "enum" | "range" => "type",
        "foreign-data wrapper" => "foreign data wrapper",
        "server" => "foreign server",
        "language" => "language",
        _ => "table",
    }
}

/// An object's privileges as `grantee:privilege[*]`, sorted and comma-separated, its owner's own left
/// out and its default (`acldefault`) read where it has none of its own, so that a revoke from
/// PUBLIC shows: `kind` is `acldefault`'s letter for the object.
fn acl(column: &str, owner: &str, kind: char) -> String {
    let kept = crate::exclude::pg_grantee_kept("x.grantee");
    format!(
        "(select string_agg(distinct format('%s:%s%s', case when x.grantee = 0 then 'PUBLIC' else pg_get_userbyid(x.grantee) end, x.privilege_type, case when x.is_grantable then '*' else '' end), ',')
           from aclexplode(coalesce({column}, acldefault('{kind}', {owner}))) x where x.grantee <> {owner} and {kept})"
    )
}

/// The privileges an object's owner has by default and has taken from itself, comma-separated, or
/// null: compared without naming the owner, so that one role's database compares with another's.
pub(crate) fn owner_lacks(column: &str, owner: &str, kind: char) -> String {
    format!(
        "(select string_agg(d.privilege_type, ',' order by d.privilege_type) from aclexplode(acldefault('{kind}', {owner})) d
           where d.grantee = {owner} and not exists (select 1 from aclexplode(coalesce({column}, acldefault('{kind}', {owner}))) x where x.grantee = {owner} and x.privilege_type = d.privilege_type))"
    )
}

/// The settings that change how a name or a value renders, pinned for the read: a role's or a
/// database's own DateStyle, say, would otherwise read as a change to every default it renders.
const PINNED: [(&str, &str); 7] = [
    ("search_path", ""),
    ("DateStyle", "ISO, MDY"),
    ("IntervalStyle", "postgres"),
    ("TimeZone", "UTC"),
    ("bytea_output", "hex"),
    ("quote_all_identifiers", "off"),
    ("standard_conforming_strings", "on"),
];

/// Whether the cast `alias` (a `pg_cast` row) is one a user made: its oid is past Postgres's pinned
/// ones. Aurora DSQL numbers its built-in casts from 20000 and refuses `create cast`, so none is
/// there (and it compares oids as signed numbers, so no bound above 2^31 tells them apart).
pub(crate) fn user_cast(dsql: bool, alias: &str) -> String {
    if dsql { "false".to_string() } else { format!("{alias}.oid >= 16384") }
}

/// The table access method `a` (a `pg_am` row) names where it is no default: none for Postgres's
/// heap, and on Aurora DSQL none for its `btree_table`, which every table there is.
pub(crate) fn table_access_method(dsql: bool) -> &'static str {
    if dsql { "nullif(nullif(a.amname, 'heap'), 'btree_table')" } else { "nullif(a.amname, 'heap')" }
}

/// Whether the column `a` (a `pg_attribute` row) has a compression of its own: on Aurora DSQL, lz4
/// is every text column's.
pub(crate) fn compressed(dsql: bool) -> &'static str {
    if dsql { "a.attcompression not in ('', 'l')" } else { "a.attcompression <> ''" }
}

/// The constraint `co` (a `pg_constraint` row) as `pg_get_constraintdef` writes it, but on Aurora
/// DSQL without the INCLUDE of a primary key, whose index there holds every column of its table.
pub(crate) fn constraint_def(dsql: bool) -> &'static str {
    if dsql {
        r"case when co.contype = 'p' then regexp_replace(pg_get_constraintdef(co.oid, false), ' INCLUDE \(.*\)$', '') else pg_get_constraintdef(co.oid, false) end"
    } else {
        "pg_get_constraintdef(co.oid, false)"
    }
}

/// The index `i` (a `pg_index` row) as `pg_get_indexdef` writes it, but on Aurora DSQL as Postgres's
/// B-tree, which its `btree_index` is to a reader, and without the INCLUDE of a primary key's index,
/// which holds every column of its table there.
pub(crate) fn index_def(dsql: bool) -> &'static str {
    if dsql {
        r"replace(case when i.indisprimary then regexp_replace(pg_get_indexdef(i.indexrelid), ' INCLUDE \(.*\)$', '') else pg_get_indexdef(i.indexrelid) end, ' USING btree_index (', ' USING btree (')"
    } else {
        "pg_get_indexdef(i.indexrelid)"
    }
}

/// The pinned settings Aurora DSQL refuses to set (`0A000`): they are fixed there at the values pinned.
const DSQL_FIXED: [&str; 3] = ["bytea_output", "quote_all_identifiers", "standard_conforming_strings"];

async fn postgres(db: &mut Db) -> Result<Vec<String>, Error> {
    let dsql = db.is_dsql();
    let pinned: Vec<(&str, &str)> = PINNED.into_iter().filter(|(name, _)| !(dsql && DSQL_FIXED.contains(name))).collect();
    let current = pinned.iter().enumerate().map(|(i, (name, _))| format!("current_setting({}) as s{i}", literal(name))).collect::<Vec<_>>().join(", ");
    let now = db.rows(&format!("select current_setting('server_version_num') as version, {current}")).await?.into_iter().next();
    let version: i64 = now.as_ref().and_then(|r| r.get("version")?.parse().ok()).unwrap_or(0);
    // Each put back as it was, since the session goes on to run migrations.
    let set = |values: &mut dyn Iterator<Item = (&str, String)>| format!("select {}", values.map(|(name, value)| format!("set_config({}, {}, false)", literal(name), literal(&value))).collect::<Vec<_>>().join(", "));
    let pin = set(&mut pinned.iter().map(|(name, value)| (*name, value.to_string())));
    let restore = set(&mut pinned.iter().enumerate().map(|(i, (name, _))| (*name, now.as_ref().and_then(|r| r.get(&format!("s{i}"))).unwrap_or_default().to_string())));
    let lines = in_flights(db, &[pin], &[restore], usize::MAX, |reads| postgres_lines(reads, version, dsql)).await?;
    // A comment's line holds its text as JSON, which is no SQL.
    Ok(lines.iter().map(|l| if l.starts_with("comment ") { l.clone() } else { pg_reread(l) }).collect())
}

/// The answers to a catalog's reads. The code that reads a catalog asks for each statement here, and
/// one no flight has answered yet is noted and reads as no rows, until [`in_flights`] sends it.
#[derive(Default)]
pub(crate) struct Reads {
    answers: HashMap<String, Result<Vec<Row>, Error>>,
    asked: Vec<String>,
    last: Vec<String>,
}

impl Reads {
    pub(crate) fn rows(&mut self, sql: impl Into<String>) -> Result<Vec<Row>, Error> {
        self.ask(sql.into(), false)
    }

    /// A read the server may refuse, as one of MySQL's privilege tables is to an account that may
    /// not read it: it goes last in its flight, after the session is put back, so that its refusal
    /// stops no other read.
    pub(crate) fn rows_last(&mut self, sql: impl Into<String>) -> Result<Vec<Row>, Error> {
        self.ask(sql.into(), true)
    }

    fn ask(&mut self, sql: String, last: bool) -> Result<Vec<Row>, Error> {
        match self.answers.get(&sql) {
            Some(answer) => answer.clone(),
            None => {
                let asked = if last { &mut self.last } else { &mut self.asked };
                if !asked.contains(&sql) {
                    asked.push(sql);
                }
                Ok(Vec::new())
            }
        }
    }
}

/// How many flights a catalog's reads may take: each read whose statement depends on another's
/// answer takes one more, as a table's own statement waits on the list of tables.
const FLIGHTS: usize = 8;

/// `read` over the answers to its reads, which go to the server together: every read a pass asks that
/// no flight answered goes in the next flight, one wait on the network for them all (on MySQL, as
/// many queries as `budget`, the server's largest packet, takes), between `pin` and `restore`, which
/// set the session for them and put it back. Its result is the first pass's that asks nothing new,
/// which every pass of the same answers is.
pub(crate) async fn in_flights<T>(db: &mut Db, pin: &[String], restore: &[String], budget: usize, mut read: impl FnMut(&mut Reads) -> Result<T, Error>) -> Result<T, Error> {
    let mut reads = Reads::default();
    for _ in 0..FLIGHTS {
        // A pass that fails on a read not answered yet may only have read no rows for it.
        let result = read(&mut reads);
        if reads.asked.is_empty() && reads.last.is_empty() {
            return result;
        }
        let (asked, last) = (std::mem::take(&mut reads.asked), std::mem::take(&mut reads.last));
        let flight: Vec<String> = pin.iter().chain(&asked).chain(restore).chain(&last).cloned().collect();
        let mut answers = db.rows_each(&flight, budget).await?;
        let lasts = answers.split_off(pin.len() + asked.len() + restore.len());
        let restored = answers.split_off(pin.len() + asked.len());
        let answered = answers.split_off(pin.len());
        for answer in answers.into_iter().chain(restored) {
            answer?;
        }
        reads.answers.extend(asked.into_iter().zip(answered).chain(last.into_iter().zip(lasts)));
    }
    Err(Error::new("couldn't finish reading the schema".into()))
}

/// Postgres's rendering of an expression as Postgres renders it once it reads that rendering back.
/// The two can differ, so a database made from another's rendering (init.sql, a replay of what the
/// diff wrote) would never read as the same schema. Two shapes change, each written here as it is
/// read back, and a rendering that has been read back is left as it is:
/// - a cast of `ARRAY[…]` of values to an array type, `(ARRAY['a'::character varying])::text[]`
///   (how `varchar_column in ('a', …)` renders), which the parser applies to each element instead:
///   `ARRAY[('a'::character varying)::text]`;
/// - an AND or OR whose first operand is the same operator, `((a AND b) AND c)`, which the parser
///   reads as one: `(a AND b AND c)`. The server stores a row `IS DISTINCT FROM` of three or more
///   columns that way, and a row `<>` once it is ORed with another term, as can a database from an
///   older server.
pub(crate) fn pg_reread(text: &str) -> String {
    if !text.contains("(ARRAY[") && !text.contains("((") {
        return text.to_string();
    }
    let mut text = text.to_string();
    while let Some(next) = reread_once(&text) {
        text = next;
    }
    text
}

/// `text` with the first shape `pg_reread` rewrites written as it is read back, if it has one.
fn reread_once(text: &str) -> Option<String> {
    let t = tokenize(text, Dialect::Postgres);
    let close = matching(&t);
    (0..t.len()).find_map(|k| array_cast_at(text, &t, &close, k).or_else(|| flattened_at(text, &t, &close, k)))
}

fn symbol(t: &[Token], k: usize, s: &str) -> bool {
    t.get(k).is_some_and(|t| t.kind == TokenKind::Symbol && t.text == s)
}

fn word(t: &[Token], k: usize, w: &str) -> bool {
    t.get(k).is_some_and(|t| t.kind == TokenKind::Word && t.text.eq_ignore_ascii_case(w))
}

/// For each `(` and `[`, the index of the token that closes it.
fn matching(t: &[Token]) -> Vec<Option<usize>> {
    let mut close = vec![None; t.len()];
    let mut open: Vec<usize> = Vec::new();
    for (k, token) in t.iter().enumerate() {
        if token.kind != TokenKind::Symbol {
            continue;
        }
        match token.text.as_str() {
            "(" | "[" => open.push(k),
            ")" | "]" => {
                if let Some(o) = open.pop() {
                    if (t[o].text == "(") == (token.text == ")") {
                        close[o] = Some(k);
                    }
                }
            }
            _ => {}
        }
    }
    close
}

/// The tokens from `from` to `to` that are not inside a bracket of their own, by index.
fn top_level(close: &[Option<usize>], from: usize, to: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut k = from;
    while k < to {
        out.push(k);
        k = close[k].map_or(k, |c| c) + 1;
    }
    out
}

/// The text of each element of the `ARRAY[…]` whose `[` is at `open`.
fn elements<'a>(text: &'a str, t: &[Token], close: &[Option<usize>], open: usize) -> Option<Vec<&'a str>> {
    let end = close[open]?;
    let commas: Vec<usize> = top_level(close, open + 1, end).into_iter().filter(|&k| symbol(t, k, ",")).collect();
    let mut bounds = vec![open];
    bounds.extend(commas);
    bounds.push(end);
    bounds.windows(2).map(|w| (w[0] + 1 < w[1]).then(|| text[t[w[0] + 1].start..t[w[1] - 1].end].trim())).collect()
}

/// The index past the type that starts at `first`, as the server writes one: words and quoted
/// names, dotted, with a modifier in parentheses. It stops at a `[` or the end.
fn type_end(t: &[Token], first: usize) -> Option<usize> {
    let mut j = first;
    let mut depth = 0;
    while let Some(token) = t.get(j) {
        match (token.kind, token.text.as_str()) {
            (TokenKind::Symbol, "[") if depth == 0 => break,
            (TokenKind::Symbol, "(") => depth += 1,
            (TokenKind::Symbol, ")") if depth > 0 => depth -= 1,
            (TokenKind::Symbol, ",") if depth > 0 => {}
            (TokenKind::Symbol, ".") | (TokenKind::Word | TokenKind::Quoted, _) => {}
            (TokenKind::Number, _) if depth > 0 => {}
            _ => return None,
        }
        j += 1;
    }
    (j > first && depth == 0).then_some(j)
}

/// The elements of an `ARRAY[…]` cast to `ty[]`, each cast as the parser casts it, where the text
/// says how. Every element of one array has one type, so a literal of a type that is no array says
/// they are all values, each then cast to `ty` (or left, where it has that type already). Elements
/// that are all `ARRAY[…]` have their own elements cast. Otherwise (`ARRAY[arr]`) they may be
/// arrays themselves, which the parser casts to `ty[]`, and it is `None`.
fn cast_elements(items: &[&str], ty: &str) -> Option<Vec<String>> {
    let read: Vec<(Vec<Token>, Vec<Option<usize>>)> = items.iter().map(|e| {
        let t = tokenize(e, Dialect::Postgres);
        let close = matching(&t);
        (t, close)
    }).collect();
    let value = |t: &[Token]| match t {
        [one] => one.kind == TokenKind::Number || word(t, 0, "TRUE") || word(t, 0, "FALSE"),
        [first, ..] => (first.kind == TokenKind::Str || word(t, 0, "NULL")) && symbol(t, 1, "::") && type_end(t, 2) == Some(t.len()),
        [] => false,
    };
    if read.iter().any(|(t, _)| value(t)) {
        // A cast goes beneath a collation: `(x COLLATE "C")` reads back as `((x)::ty COLLATE "C")`
        // where `ty` takes a collation, and as `(x)::ty`, without it, where it doesn't. Which types
        // take one the text says for the character types alone.
        let collatable = ["text", "name", "bpchar", "character", "character varying"].iter().any(|c| ty == *c || ty.strip_prefix(c).is_some_and(|m| m.starts_with('(')));
        let cast = |(e, (t, close)): (&&str, &(Vec<Token>, Vec<Option<usize>>))| {
            let last = t.len().saturating_sub(1);
            let collate = (symbol(t, 0, "(") && close[0] == Some(last)).then(|| top_level(close, 1, last).into_iter().find(|&k| word(t, k, "COLLATE"))).flatten();
            match collate {
                Some(c) if collatable && c > 1 && c + 1 < last && t[c + 1..last].iter().all(|n| matches!(n.kind, TokenKind::Word | TokenKind::Quoted) || n.text == ".") => Some(format!("(({})::{ty} COLLATE {})", &e[t[1].start..t[c - 1].end], &e[t[c + 1].start..t[last - 1].end])),
                Some(_) => None,
                None if e.ends_with(&format!("::{ty}")) => Some(e.to_string()),
                None => Some(format!("({e})::{ty}")),
            }
        };
        return items.iter().zip(&read).map(cast).collect();
    }
    items
        .iter()
        .zip(&read)
        .map(|(e, (t, close))| {
            if !(word(t, 0, "ARRAY") && symbol(t, 1, "[") && close[1] == Some(t.len() - 1)) {
                return None;
            }
            Some(format!("ARRAY[{}]", cast_elements(&elements(e, t, close, 1)?, ty)?.join(", ")))
        })
        .collect()
}

/// `(ARRAY[e, …])::ty[]` at `k`, written as `ARRAY[(e)::ty, …]`.
fn array_cast_at(text: &str, t: &[Token], close: &[Option<usize>], k: usize) -> Option<String> {
    if !(symbol(t, k, "(") && word(t, k + 1, "ARRAY") && symbol(t, k + 2, "[")) {
        return None;
    }
    let end = close[k + 2]?;
    if close[k]? != end + 1 || !symbol(t, end + 2, "::") {
        return None;
    }
    let first = end + 3;
    let j = type_end(t, first)?;
    if !(symbol(t, j, "[") && symbol(t, j + 1, "]")) {
        return None;
    }
    let ty = &text[t[first].start..t[j - 1].end];
    let items = elements(text, t, close, k + 2)?;
    if items.is_empty() {
        return None;
    }
    Some(format!("{}ARRAY[{}]{}", &text[..t[k].start], cast_elements(&items, ty)?.join(", "), &text[t[j + 1].end..]))
}

/// `((a AND b) AND c)` at `k`, written as `(a AND b AND c)`, and the same for OR.
fn flattened_at(text: &str, t: &[Token], close: &[Option<usize>], k: usize) -> Option<String> {
    if !(symbol(t, k, "(") && symbol(t, k + 1, "(")) {
        return None;
    }
    let (end, inner) = (close[k]?, close[k + 1]?);
    let op = ["AND", "OR"].into_iter().find(|op| word(t, inner + 1, op))?;
    // Both are that operator's own: each joins its operands with it alone. BETWEEN, whose AND is
    // its own, is never rendered as such in an expression, but a window's frame is.
    let joins_with_op = |from: usize, to: usize| {
        let top = top_level(close, from, to);
        top.iter().any(|&i| word(t, i, op)) && !top.iter().any(|&i| ["AND", "OR", "BETWEEN"].iter().any(|w| *w != op && word(t, i, w)))
    };
    if inner < k + 3 || !joins_with_op(k + 2, inner) || !joins_with_op(k + 1, end) {
        return None;
    }
    Some(format!("{}{}{}", &text[..t[k + 1].start], &text[t[k + 2].start..t[inner - 1].end], &text[t[inner].end..]))
}

fn postgres_lines(reads: &mut Reads, version: i64, dsql: bool) -> Result<Vec<String>, Error> {
    let mut lines = Vec::new();
    let ns = user_ns();
    let (kept_s, kept_sx, kept_x) = (on_a_kept_table("s"), on_a_kept_table("sx"), on_a_kept_table("x"));
    // Another tool's publications, and the tables of another tool's a publication of the project's lists.
    let (published, tool_publication, tool_publication_pb) = (pg_published("c", "n"), pg_tool_publication("p"), pg_tool_publication("pb"));

    for r in reads
        .rows(format!(
            "select n.nspname as name, {} as acl, {} as owner_lacks, obj_description(n.oid, 'pg_namespace') as comment from pg_namespace n where {ns} and {} and {} and {}",
            acl("n.nspacl", "n.nspowner", 'n'),
            owner_lacks("n.nspacl", "n.nspowner", 'n'),
            not_extension("pg_namespace", "n"),
            not_platform_schema("n"),
            pg_not_history_schema("n")
        ))?
    {
        let name = r.text("name");
        lines.push(format!("schema {name}"));
        if let Some(acl) = r.get("acl") {
            lines.push(format!("grant schema {name} {acl}"));
        }
        if let Some(lacks) = r.get("owner_lacks") {
            lines.push(format!("owner schema {name} lacks {lacks}"));
        }
        if let Some(comment) = r.get("comment") {
            lines.push(format!("comment schema {name} {}", json(comment)));
        }
    }
    // An extension's version is the server's: an unversioned `create extension` replays at today's
    // default, so a database that installed an older one would drift after every server upgrade.
    // `plpgsql` is every database's, and one the platform's owner has in its own schema or in
    // `pg_catalog` (Azure's `pgaadauth`) the platform's; one the project made is compared wherever it
    // is, `pg_catalog` included, where a trusted extension may be put by a role that is no superuser,
    // and one in a schema of the project's is compared whoever owns it.
    for r in reads
        .rows(format!(
            "select x.extname as name, n.nspname as schema from pg_extension x join pg_namespace n on n.oid = x.extnamespace where x.extname <> 'plpgsql' and {}",
            project_extension("x", "n")
        ))?
    {
        lines.push(format!("extension {} schema={}", r.text("name"), r.text("schema")));
    }

    // Relations: tables, partitioned tables, views, materialized views, foreign tables, composite types.
    let table_am = table_access_method(dsql);
    let kept = crate::exclude::pg_grantee_kept("x.grantee");
    for r in reads
        .rows(format!(
            "select format('%I.%I', n.nspname, c.relname) as name, c.relkind as kind, c.relpersistence as persistence,
              c.relrowsecurity as rls, c.relforcerowsecurity as force,
              (select string_agg(o, ', ' order by o) from (select unnest(c.reloptions) as o union all select 'toast.' || unnest(tc.reloptions) from pg_class tc where tc.oid = c.reltoastrelid) x) as options,
              (select {table_am} from pg_am a where a.oid = c.relam) as am,
              pg_get_expr(c.relpartbound, c.oid) as bound,
              (select string_agg(format('%I.%I', pn.nspname, pc.relname), ', ' order by i.inhseqno) from pg_inherits i join pg_class pc on pc.oid = i.inhparent join pg_namespace pn on pn.oid = pc.relnamespace where i.inhrelid = c.oid) as parent,
              case when c.relkind = 'p' then pg_get_partkeydef(c.oid) end as partkey,
              (select format('%I.%I', tn.nspname, ty.typname) from pg_type ty join pg_namespace tn on tn.oid = ty.typnamespace where ty.oid = c.reloftype) as of_type,
              (select string_agg(distinct format('%s:%s%s', case when x.grantee = 0 then 'PUBLIC' else pg_get_userbyid(x.grantee) end, x.privilege_type, case when x.is_grantable then '*' else '' end), ',')
                 from aclexplode(c.relacl) x where x.grantee <> c.relowner and {kept}) as acl,
              {} as owner_lacks,
              obj_description(c.oid, 'pg_class') as comment,
              case when c.relkind in ('r', 'p') then case c.relreplident when 'f' then 'full' when 'n' then 'nothing'
                when 'i' then (select format('using index %I', ic.relname) from pg_index i join pg_class ic on ic.oid = i.indexrelid where i.indrelid = c.oid and i.indisreplident) end end as replica,
              (select format('server %I', fs.srvname) || coalesce(' options (' || (select string_agg(o, ', ' order by o) from unnest(ft.ftoptions) o) || ')', '')
                 from pg_foreign_table ft join pg_foreign_server fs on fs.oid = ft.ftserver where ft.ftrelid = c.oid) as foreign_server
            from pg_class c join pg_namespace n on n.oid = c.relnamespace
            where c.relkind in ('r', 'p', 'v', 'm', 'f', 'c') and {ns} and {} and {} and {}
              and not exists (select 1 from pg_depend e where e.classid = 'pg_type'::regclass and e.objid = c.reltype and e.deptype = 'e')",
            owner_lacks("c.relacl", "c.relowner", 'r'),
            not_extension("pg_class", "c"),
            project_relation("c", "n"),
            pg_not_history("c")
        ))?
    {
        let kind = match r.text("kind") {
            "r" | "p" => "table",
            "v" => "view",
            "m" => "materialized view",
            "f" => "foreign table",
            _ => "type",
        };
        let name = r.text("name");
        let mut parts = vec![format!("{kind} {name}")];
        if r.text("kind") == "p" {
            parts.push(format!("partition by {}", r.text("partkey")));
        }
        match (r.get("bound"), r.get("parent")) {
            (Some(bound), _) => parts.push(format!("partition of {} {bound}", r.text("parent"))),
            (None, Some(parent)) if kind == "table" => parts.push(format!("inherits {parent}")),
            _ => {}
        }
        // A typed table, whose columns are its type's attributes.
        if let Some(ty) = r.get("of_type") {
            parts.push(format!("of {ty}"));
        }
        if r.text("persistence") == "u" {
            parts.push("unlogged".into());
        }
        // A table's storage, where it is not Postgres's own heap: a column store's, such as Citus
        // columnar's or pg_duckdb's.
        if let Some(am) = r.get("am") {
            parts.push(format!("using {am}"));
        }
        if r.flag("rls") {
            parts.push("row level security".into());
        }
        if r.flag("force") {
            parts.push("force row level security".into());
        }
        if let Some(options) = r.get("options") {
            parts.push(format!("with ({options})"));
        }
        // A foreign table's rows are its server's, read with its options.
        if let Some(server) = r.get("foreign_server") {
            parts.push(server.to_string());
        }
        lines.push(parts.join(" "));
        // What logical replication sends of a row an update or delete changes: Supabase Realtime
        // needs `full` to send the old row.
        if let Some(replica) = r.get("replica") {
            lines.push(format!("replica {name} identity {replica}"));
        }
        if let Some(acl) = r.get("acl") {
            lines.push(format!("grant {name} {acl}"));
        }
        if let Some(lacks) = r.get("owner_lacks") {
            lines.push(format!("owner {name} lacks {lacks}"));
        }
        if let Some(comment) = r.get("comment") {
            lines.push(format!("comment {name} {}", json(comment)));
        }
    }

    // A composite type's attributes in their order, which every use of the type is positional in
    // (`row(1, 2)::pair`), where a table's columns are compared as a set.
    for r in reads
        .rows(format!(
            "select format('%I.%I', n.nspname, c.relname) as rel, string_agg(format('%I', a.attname), ', ' order by a.attnum) as attrs
            from pg_class c join pg_namespace n on n.oid = c.relnamespace join pg_attribute a on a.attrelid = c.oid
            where c.relkind = 'c' and a.attnum > 0 and not a.attisdropped and {ns} and {} and {}
              and not exists (select 1 from pg_depend e where e.classid = 'pg_type'::regclass and e.objid = c.reltype and e.deptype = 'e')
            group by 1",
            not_extension("pg_class", "c"),
            project_relation("c", "n")
        ))?
    {
        lines.push(format!("attributes {} ({})", r.text("rel"), r.text("attrs")));
    }

    let compressed = compressed(dsql);
    for r in reads
        .rows(format!(
            "select format('%I.%I', n.nspname, c.relname) as rel, a.attname as name, format_type(a.atttypid, a.atttypmod) as type, a.attnotnull as notnull,
              pg_get_expr(d.adbin, d.adrelid) as def, a.attidentity as identity, {} as identity_options, a.attgenerated as generated,
              case when a.attcollation <> t.typcollation then (select format('%I.%I', cn.nspname, co.collname) from pg_collation co join pg_namespace cn on cn.oid = co.collnamespace where co.oid = a.attcollation) end as collation,
              col_description(c.oid, a.attnum) as comment,
              concat_ws(' ', case when a.attstorage <> t.typstorage then 'storage=' || a.attstorage::text end, case when {compressed} then 'compression=' || a.attcompression::text end,
                case when coalesce(a.attstattarget, -1) >= 0 then 'statistics=' || a.attstattarget end, 'options=' || (select string_agg(o, ',' order by o) from unnest(a.attoptions) o where left(o, 10) = 'n_distinct')) as settings,
              exists (select 1 from pg_constraint nn where nn.conrelid = c.oid and nn.contype = 'n' and nn.connoinherit and nn.conkey = array[a.attnum]) as noinherit,
              exists (select 1 from pg_constraint nn where nn.conrelid = c.oid and nn.contype = 'n' and not nn.convalidated and nn.conkey = array[a.attnum]) as nn_invalid,
              (select nn.conname from pg_constraint nn where nn.conrelid = c.oid and nn.contype = 'n' and nn.conislocal and nn.coninhcount = 0 and nn.conkey = array[a.attnum]
                and not (left(nn.conname, length(left(c.relname || '_' || a.attname || '_not_null', 63))) = left(c.relname || '_' || a.attname || '_not_null', 63)
                  and substr(nn.conname, length(left(c.relname || '_' || a.attname || '_not_null', 63)) + 1) ~ '^[0-9]*$')) as nn_named,
              (select string_agg(distinct format('%s:%s%s', case when x.grantee = 0 then 'PUBLIC' else pg_get_userbyid(x.grantee) end, x.privilege_type, case when x.is_grantable then '*' else '' end), ',')
                 from aclexplode(a.attacl) x where x.grantee <> c.relowner and {kept}) as acl
            from pg_attribute a join pg_class c on c.oid = a.attrelid join pg_namespace n on n.oid = c.relnamespace join pg_type t on t.oid = a.atttypid
            left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum
            where a.attnum > 0 and not a.attisdropped and c.relkind in ('r', 'p', 'v', 'm', 'f', 'c') and {ns} and {} and {} and {}
              and not exists (select 1 from pg_depend e where e.classid = 'pg_type'::regclass and e.objid = c.reltype and e.deptype = 'e')",
            identity_options("a"),
            not_extension("pg_class", "c"),
            project_relation("c", "n"),
            pg_not_history("c")
        ))?
    {
        let column = format!("{}.{}", r.text("rel"), r.text("name"));
        let mut parts = vec![format!("column {column} {}", r.text("type"))];
        if r.flag("notnull") {
            parts.push(if r.flag("noinherit") { "not null no inherit".into() } else { "not null".into() });
            // Postgres 18's not null left unvalidated against the rows, and one named otherwise than
            // Postgres would name it.
            if r.flag("nn_invalid") {
                parts.push("not valid".into());
            }
            if let Some(n) = r.get("nn_named") {
                parts.push(format!("named {n}"));
            }
        }
        let options = r.get("identity_options").map(|o| format!(" ({o})")).unwrap_or_default();
        match (r.text("identity"), r.text("generated")) {
            ("a", _) => parts.push(format!("generated always as identity{options}")),
            ("d", _) => parts.push(format!("generated by default as identity{options}")),
            (_, g) if !g.is_empty() => parts.push(format!("generated always as ({}) {}", r.text("def"), if g == "s" { "stored" } else { "virtual" })),
            _ => {
                if let Some(def) = r.get("def") {
                    parts.push(format!("default {def}"));
                }
            }
        }
        if let Some(collation) = r.get("collation") {
            parts.push(format!("collate {collation}"));
        }
        // How its values are kept, and how closely the planner samples them.
        if let Some(settings) = r.get("settings").filter(|s| !s.is_empty()) {
            parts.push(settings.to_string());
        }
        lines.push(parts.join(" "));
        // A privilege on the column alone: `grant select (email) on users to …`.
        if let Some(acl) = r.get("acl") {
            lines.push(format!("grant {column} {acl}"));
        }
        if let Some(comment) = r.get("comment") {
            lines.push(format!("comment {column} {}", json(comment)));
        }
    }

    // Constraints (not the not-null ones Postgres 18 records, which the columns carry).
    let constraint_def = constraint_def(dsql);
    for r in reads
        .rows(format!(
            "select case when c.oid is not null then format('%I.%I', n.nspname, c.relname) else format('%I.%I', tn.nspname, t.typname) end as rel,
              -- A foreign key's copy for each partition of the table it references is named in the
              -- order the partitions were made: it is read as its key's, for that partition.
              case when pc.conrelid = co.conrelid then pc.conname || ' for ' || format('%I.%I', fn.nspname, fc.relname) else co.conname end as name,
              {constraint_def} as def
            from pg_constraint co
            left join pg_constraint pc on pc.oid = co.conparentid
            left join pg_class fc on fc.oid = co.confrelid left join pg_namespace fn on fn.oid = fc.relnamespace
            left join pg_class c on c.oid = co.conrelid left join pg_namespace n on n.oid = c.relnamespace
            left join pg_type t on t.oid = co.contypid left join pg_namespace tn on tn.oid = t.typnamespace
            where co.contype <> 'n' and {} and (c.oid is null or {})
              and not exists (select 1 from pg_depend e where e.classid = 'pg_class'::regclass and e.objid = co.conrelid and e.deptype = 'e')
              and {} and {}",
            pg_user_ns("coalesce(n.nspname, tn.nspname)"),
            pg_not_history("c"),
            format!("(case when c.oid is not null then {} else {} end)", project_relation("c", "n"), not_platform("t.typowner")),
            not_extension("pg_constraint", "co")
        ))?
    {
        // The server's rendering says DEFERRABLE, INITIALLY DEFERRED and NOT VALID itself.
        lines.push(format!("constraint {} {} {}", r.text("rel"), r.text("name"), r.text("def")));
    }

    let index_def = index_def(dsql);
    for r in reads
        .rows(format!(
            "select {index_def} as def, i.indisvalid or t.relkind = 'p' as valid, i.indisready as ready, i.indisclustered as clustered,
              (select string_agg(a.attnum || '=' || a.attstattarget, ',' order by a.attnum) from pg_attribute a where a.attrelid = i.indexrelid and coalesce(a.attstattarget, -1) >= 0) as stattargets,
              (select format('%I.%I', pn.nspname, pc.relname) from pg_inherits h join pg_class pc on pc.oid = h.inhparent join pg_namespace pn on pn.oid = pc.relnamespace where h.inhrelid = i.indexrelid) as parent
            from pg_index i join pg_class c on c.oid = i.indexrelid join pg_namespace n on n.oid = c.relnamespace join pg_class t on t.oid = i.indrelid
            where {ns} and {} and {} and {}
              and not exists (select 1 from pg_depend e where e.classid = 'pg_class'::regclass and e.objid = t.oid and e.deptype = 'e')",
            not_extension("pg_class", "c"),
            project_relation("t", "n"),
            pg_not_history("t")
        ))?
    {
        // A partitioned table's index is valid once every partition has an index attached to it, so
        // its validity is a fact about which partitions there are, which is data: it is read from
        // each partition's own index, attached or not, and never from the partitioned table's.
        // A partition's index attached to its table's, as every partition's must be for that one to be valid.
        let attached = r.get("parent").map(|p| format!(" attached to {p}")).unwrap_or_default();
        // How closely the planner samples an expression column of it, where set.
        let statistics = r.get("stattargets").map(|t| format!(" statistics ({t})")).unwrap_or_default();
        lines.push(format!("index {}{}{}{attached}{}{statistics}", r.text("def"), if r.flag("valid") { "" } else { " (invalid)" }, if r.flag("ready") { "" } else { " (not ready)" }, if r.flag("clustered") { " (clustered)" } else { "" }));
    }

    for r in reads
        .rows(format!(
            "select format('%I.%I', n.nspname, c.relname) as name, pg_get_viewdef(c.oid, false) as def
            from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relkind in ('v', 'm') and {ns} and {} and {} and {}",
            pg_not_history("c"),
            not_extension("pg_class", "c"),
            project_relation("c", "n")
        ))?
    {
        lines.push(format!("view {} as {}", r.text("name"), one_line(r.text("def"))));
    }

    for r in reads
        .rows(format!(
            "select format('%I.%I', n.nspname, c.relname) as name, format_type(s.seqtypid, null) as type, s.seqstart as start, s.seqincrement as inc,
              s.seqmin as min, s.seqmax as max, s.seqcache as cache, s.seqcycle as cycle, c.relpersistence = 'u' as unlogged,
              (select format('%I.%I.%I', tn.nspname, t.relname, a.attname) from pg_depend d join pg_class t on t.oid = d.refobjid join pg_namespace tn on tn.oid = t.relnamespace
                 join pg_attribute a on a.attrelid = d.refobjid and a.attnum = d.refobjsubid where d.classid = 'pg_class'::regclass and d.objid = c.oid and d.deptype = 'a') as owned
            from pg_sequence s join pg_class c on c.oid = s.seqrelid join pg_namespace n on n.oid = c.relnamespace
            where {ns} and {} and {} and {}
              and not exists (select 1 from pg_depend d where d.classid = 'pg_class'::regclass and d.objid = c.oid and d.deptype = 'i')",
            not_extension("pg_class", "c"),
            project_relation("c", "n"),
            pg_not_history("c")
        ))?
    {
        lines.push(format!(
            "sequence {} as {} start {} increment {} min {} max {} cache {}{}{}{}",
            r.text("name"),
            r.text("type"),
            r.text("start"),
            r.text("inc"),
            r.text("min"),
            r.text("max"),
            r.text("cache"),
            if r.flag("cycle") { " cycle" } else { "" },
            r.get("owned").map(|o| format!(" owned by {o}")).unwrap_or_default(),
            if r.flag("unlogged") { " unlogged" } else { "" }
        ));
    }

    for r in reads
        .rows(format!(
            "select format('%I.%I', n.nspname, t.typname) as name, t.typtype as kind,
              (select string_agg(format('%s', to_json(e.enumlabel::text)), ', ' order by e.enumsortorder) from pg_enum e where e.enumtypid = t.oid) as labels,
              case when t.typtype = 'd' then format_type(t.typbasetype, t.typtypmod) end as base, t.typnotnull as notnull, t.typdefault as def,
              case when t.typtype = 'd' and t.typcollation <> (select b.typcollation from pg_type b where b.oid = t.typbasetype) then (select format('%I.%I', cn.nspname, co.collname) from pg_collation co join pg_namespace cn on cn.oid = co.collnamespace where co.oid = t.typcollation) end as collation,
              (select concat_ws(' ', 'subtype=' || format_type(rg.rngsubtype, null),
                  case when rg.rngcollation <> 0 then 'collate=' || (select format('%I.%I', cn.nspname, co.collname) from pg_collation co join pg_namespace cn on cn.oid = co.collnamespace where co.oid = rg.rngcollation) end,
                  'opclass=' || (select format('%I.%I', on_.nspname, oc.opcname) from pg_opclass oc join pg_namespace on_ on on_.oid = oc.opcnamespace where oc.oid = rg.rngsubopc),
                  case when rg.rngcanonical <> 0 then 'canonical=' || rg.rngcanonical::regproc::text end,
                  case when rg.rngsubdiff <> 0 then 'diff=' || rg.rngsubdiff::regproc::text end,
                  'multirange=' || rg.rngmultitypid::regtype::text)
                from pg_range rg where rg.rngtypid = t.oid) as range
            from pg_type t join pg_namespace n on n.oid = t.typnamespace
            where t.typtype in ('e', 'd', 'r') and {ns} and {} and {}",
            not_extension("pg_type", "t"),
            not_platform("t.typowner")
        ))?
    {
        let name = r.text("name");
        match r.text("kind") {
            "e" => lines.push(format!("enum {name} ({})", r.text("labels"))),
            "d" => lines.push(format!(
                "domain {name} as {}{}{}{}",
                r.text("base"),
                r.get("collation").map(|c| format!(" collate {c}")).unwrap_or_default(),
                if r.flag("notnull") { " not null" } else { "" },
                r.get("def").map(|d| format!(" default {d}")).unwrap_or_default()
            )),
            _ => lines.push(format!("range {name} {}", r.text("range"))),
        }
    }

    for r in reads
        .rows(format!(
            "select pg_get_functiondef(p.oid) as def from pg_proc p join pg_namespace n on n.oid = p.pronamespace
            where p.prokind in ('f', 'p', 'w') and {ns} and {} and {}",
            not_extension("pg_proc", "p"),
            not_platform("p.proowner")
        ))?
    {
        lines.push(format!("function {}", r.text("def").trim()));
    }

    for r in reads
        .rows(format!(
            "select pg_get_triggerdef(tg.oid, false) as def, tg.tgenabled as enabled
            from pg_trigger tg join pg_class c on c.oid = tg.tgrelid join pg_namespace n on n.oid = c.relnamespace join pg_proc f on f.oid = tg.tgfoid
            where not tg.tgisinternal and {ns} and {} and {} and {} and not {}",
            not_extension("pg_class", "c"),
            not_platform("f.proowner"),
            pg_not_history("c"),
            pg_tool_trigger("tg")
        ))?
    {
        let enabled = r.text("enabled");
        lines.push(format!("trigger {}{}", r.text("def"), if enabled == "O" { String::new() } else { format!(" enabled={enabled}") }));
    }

    for r in reads
        .rows(format!(
            "select format('%I.%I', n.nspname, c.relname) as rel, p.polname as name, p.polcmd as cmd, p.polpermissive as permissive,
              (select string_agg(case when r = 0 then 'PUBLIC' else pg_get_userbyid(r) end, ',' order by 1) from unnest(p.polroles) r) as roles,
              pg_get_expr(p.polqual, p.polrelid) as qual, pg_get_expr(p.polwithcheck, p.polrelid) as check
            from pg_policy p join pg_class c on c.oid = p.polrelid join pg_namespace n on n.oid = c.relnamespace where {ns} and {} and {}",
            pg_not_history("c"),
            // One on an extension's table is the extension's, as pg_dump has it (pg_cron's on `cron.job`).
            not_extension("pg_class", "c")
        ))?
    {
        lines.push(format!(
            "policy {} {} {} for {} to {}{}{}",
            r.text("rel"),
            r.text("name"),
            if r.flag("permissive") { "permissive" } else { "restrictive" },
            r.text("cmd"),
            r.text("roles"),
            r.get("qual").map(|q| format!(" using ({q})")).unwrap_or_default(),
            r.get("check").map(|c| format!(" with check ({c})")).unwrap_or_default()
        ));
    }

    for r in reads
        .rows(format!(
            "select format('aggregate %s (%s) kind=%s', p.oid::regprocedure, ({}), a.aggkind) as line
            from pg_aggregate a join pg_proc p on p.oid = a.aggfnoid join pg_namespace n on n.oid = p.pronamespace
            where {ns} and {} and {}
            union all select 'rule ' || pg_get_ruledef(r.oid, false) || case r.ev_enabled when 'O' then '' else ' enabled=' || r.ev_enabled::text end from pg_rewrite r join pg_class c on c.oid = r.ev_class join pg_namespace n on n.oid = c.relnamespace
            where r.rulename <> '_RETURN' and {ns} and {} and {} and {} and {}
            union all select 'statistics ' || pg_get_statisticsobjdef(s.oid) from pg_statistic_ext s join pg_namespace n on n.oid = s.stxnamespace where {ns} and {kept_s} and {}",
            aggregate_options("p"),
            not_extension("pg_proc", "p"),
            not_platform("p.proowner"),
            project_relation("c", "n"),
            not_extension("pg_class", "c"),
            not_extension("pg_rewrite", "r"),
            pg_not_history("c"),
            format!("({} or {})", not_platform("s.stxowner"), not_platform_schema("n"))
        ))?
    {
        let line = r.text("line");
        lines.push(line.strip_prefix("statistics ").map(|d| format!("statistics {}", statistics_def(d))).unwrap_or_else(|| line.to_string()));
    }

    // Privileges on sequences, functions and types, and comments on what is not a relation.
    for r in reads
        .rows(format!(
            "select coalesce((select 'sequence of identity ' || format('%I.%I.%I', tn.nspname, tc.relname, ta.attname) from pg_depend d join pg_class tc on tc.oid = d.refobjid join pg_namespace tn on tn.oid = tc.relnamespace
                join pg_attribute ta on ta.attrelid = tc.oid and ta.attnum = d.refobjsubid where d.classid = 'pg_class'::regclass and d.objid = c.oid and d.refclassid = 'pg_class'::regclass and d.deptype = 'i'),
                'sequence ' || format('%I.%I', n.nspname, c.relname)) as name, {} as acl, obj_description(c.oid, 'pg_class') as comment, {} as owner_lacks
            from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relkind = 'S' and {ns} and {} and {} and {}
            union all select 'function ' || format('%s', p.oid::regprocedure), {}, obj_description(p.oid, 'pg_proc'), {}
            from pg_proc p join pg_namespace n on n.oid = p.pronamespace where {ns} and {} and {}
            union all select 'type ' || format('%I.%I', n.nspname, t.typname), {}, obj_description(t.oid, 'pg_type'), {}
            from pg_type t join pg_namespace n on n.oid = t.typnamespace where (t.typtype in ('e', 'd', 'r', 'b') or exists (select 1 from pg_class ct where ct.oid = t.typrelid and ct.relkind = 'c')) and t.typelem = 0 and {ns} and {} and {}
            union all select 'index ' || format('%I.%I', n.nspname, c.relname), null, obj_description(c.oid, 'pg_class'), null
            from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relkind in ('i', 'I') and {ns} and {} and {} and {}
            union all select 'constraint ' || format('%I', co.conname) || ' on ' || case when cc.oid is not null then format('%I.%I', cn.nspname, cc.relname) else format('%I.%I', tn.nspname, ct.typname) end, null, obj_description(co.oid, 'pg_constraint'), null
            from pg_constraint co left join pg_class cc on cc.oid = co.conrelid left join pg_namespace cn on cn.oid = cc.relnamespace
              left join pg_type ct on ct.oid = co.contypid left join pg_namespace tn on tn.oid = ct.typnamespace
            where {} and (cc.oid is null or {})
            union all select 'statistics ' || format('%I.%I', n.nspname, sx.stxname), null, obj_description(sx.oid, 'pg_statistic_ext'), null
            from pg_statistic_ext sx join pg_namespace n on n.oid = sx.stxnamespace where {ns} and {kept_sx}
            union all select 'trigger ' || format('%I', tg.tgname) || ' on ' || format('%I.%I', n.nspname, c.relname), null, obj_description(tg.oid, 'pg_trigger'), null
            from pg_trigger tg join pg_class c on c.oid = tg.tgrelid join pg_namespace n on n.oid = c.relnamespace where not tg.tgisinternal and {ns} and {} and not {}
            union all select 'policy ' || format('%I', po.polname) || ' on ' || format('%I.%I', n.nspname, c.relname), null, obj_description(po.oid, 'pg_policy'), null
            from pg_policy po join pg_class c on c.oid = po.polrelid join pg_namespace n on n.oid = c.relnamespace where {ns} and {} and {}
            union all select 'collation ' || format('%I.%I', n.nspname, co.collname), null, obj_description(co.oid, 'pg_collation'), null
            from pg_collation co join pg_namespace n on n.oid = co.collnamespace where {ns} and {}
            union all select 'publication ' || format('%I', pb.pubname), null, obj_description(pb.oid, 'pg_publication'), null from pg_publication pb where not {tool_publication_pb}
            union all select 'rule ' || format('%I', ru.rulename) || ' on ' || format('%I.%I', n.nspname, c.relname), null, obj_description(ru.oid, 'pg_rewrite'), null
            from pg_rewrite ru join pg_class c on c.oid = ru.ev_class join pg_namespace n on n.oid = c.relnamespace where ru.rulename <> '_RETURN' and {ns} and {}
            union all select 'event trigger ' || format('%I', et.evtname), null, obj_description(et.oid, 'pg_event_trigger'), null from pg_event_trigger et where {}
            union all select 'foreign data wrapper ' || format('%I', w.fdwname), {}, obj_description(w.oid, 'pg_foreign_data_wrapper'), null from pg_foreign_data_wrapper w where {}
            union all select 'server ' || format('%I', sv.srvname), {}, obj_description(sv.oid, 'pg_foreign_server'), null from pg_foreign_server sv where {}
            union all select 'extension ' || format('%I', x.extname), null, nullif(obj_description(x.oid, 'pg_extension'), (select a.comment from pg_available_extensions a where a.name = x.extname)), null
            from pg_extension x join pg_namespace n on n.oid = x.extnamespace where {}
            union all select 'language ' || format('%I', l.lanname), null, obj_description(l.oid, 'pg_language'), null from pg_language l where l.lanpltrusted",
            acl("c.relacl", "c.relowner", 's'),
            owner_lacks("c.relacl", "c.relowner", 's'),
            not_extension("pg_class", "c"),
            project_relation("c", "n"),
            pg_not_history("c"),
            acl("p.proacl", "p.proowner", 'f'),
            owner_lacks("p.proacl", "p.proowner", 'f'),
            not_extension("pg_proc", "p"),
            not_platform("p.proowner"),
            acl("t.typacl", "t.typowner", 'T'),
            owner_lacks("t.typacl", "t.typowner", 'T'),
            not_extension("pg_type", "t"),
            not_platform("t.typowner"),
            not_extension("pg_class", "c"),
            project_relation("c", "n"),
            pg_not_history("c"),
            pg_user_ns("coalesce(cn.nspname, tn.nspname)"),
            pg_not_history("cc"),
            pg_not_history("c"),
            pg_tool_trigger("tg"),
            pg_not_history("c"),
            not_extension("pg_class", "c"),
            not_extension("pg_collation", "co"),
            pg_not_history("c"),
            not_extension("pg_event_trigger", "et"),
            acl("w.fdwacl", "w.fdwowner", 'F'),
            not_extension("pg_foreign_data_wrapper", "w"),
            acl("sv.srvacl", "sv.srvowner", 'S'),
            not_platform("sv.srvowner"),
            project_extension("x", "n"),
        ))?
    {
        let name = r.text("name");
        if let Some(acl) = r.get("acl") {
            lines.push(format!("grant {name} {acl}"));
        }
        if let Some(lacks) = r.get("owner_lacks") {
            lines.push(format!("owner {name} lacks {lacks}"));
        }
        if let Some(comment) = r.get("comment") {
            lines.push(format!("comment {name} {}", json(comment)));
        }
    }

    // Publications, with what each publishes; base types, with the functions that make them.
    for r in reads
        .rows(format!(
            "select format('publication %I%s%s%s operations=%s%s', p.pubname, case when p.puballtables then ' all tables' else '' end, {},
              coalesce(' tables=' || (select string_agg(format('%I.%I', n.nspname, c.relname){}{}, ', ' order by format('%I.%I', n.nspname, c.relname))
                from pg_publication_rel pr join pg_class c on c.oid = pr.prrelid join pg_namespace n on n.oid = c.relnamespace where pr.prpubid = p.oid and {published}), ''),
              concat_ws(',', case when p.pubinsert then 'insert' end, case when p.pubupdate then 'update' end, case when p.pubdelete then 'delete' end, case when p.pubtruncate then 'truncate' end),
              case when p.pubviaroot then ' via root' else '' end) || {} || {} as line
            from pg_publication p where {} and not {} and not {tool_publication}
            union all select format('base type %I.%I input=%s output=%s receive=%s send=%s typmod_in=%s typmod_out=%s analyze=%s length=%s byval=%s align=%s storage=%s category=%s preferred=%s delimiter=%s collatable=%s default=%s',
              n.nspname, t.typname, t.typinput, t.typoutput, t.typreceive, t.typsend, t.typmodin, t.typmodout, t.typanalyze, t.typlen, t.typbyval, t.typalign, t.typstorage, t.typcategory, t.typispreferred, t.typdelim, t.typcollation <> 0, coalesce(t.typdefault, ''))
            from pg_type t join pg_namespace n on n.oid = t.typnamespace where t.typtype = 'b' and t.typelem = 0 and t.typarray <> 0 and {ns} and {} and {}
            union all select format('shell type %I.%I', n.nspname, t.typname) from pg_type t join pg_namespace n on n.oid = t.typnamespace where t.typtype = 'p' and not t.typisdefined and {ns} and {} and {}",
            // A publication of all sequences, and a table all tables leave out, are Postgres 19's.
            if version >= 190000 { "case when p.puballsequences then ' all sequences' else '' end" } else { "''" },
            // A table's row filter and column list, and a publication's schemas, are Postgres 15's.
            if version >= 150000 {
                " || coalesce(' where (' || pg_get_expr(pr.prqual, pr.prrelid) || ')', '')
                  || coalesce(' (' || (select string_agg(format('%I', a.attname), ', ' order by a.attnum) from pg_attribute a where a.attrelid = pr.prrelid and a.attnum = any (pr.prattrs)) || ')', '')"
            } else {
                ""
            },
            if version >= 190000 { " || case when pr.prexcept then ' except' else '' end" } else { "" },
            if version >= 150000 {
                format!("coalesce(' schemas=' || (select string_agg(format('%I', pn.nspname), ', ' order by 1) from pg_publication_namespace pp join pg_namespace pn on pn.oid = pp.pnnspid where pp.pnpubid = p.oid and not {}), '')", pg_tool_schema("pn.nspname"))
            } else {
                "''".to_string()
            },
            // Whether it publishes its tables' stored generated columns is Postgres 18's.
            if version >= 180000 { "case when p.pubgencols = 's' then ' generated columns stored' else '' end" } else { "''" },
            not_platform("p.pubowner"),
            // The platform's publication, as it makes it, is in every database of the platform's.
            platform_publication_as_made("p", version),
            not_extension("pg_type", "t"),
            not_platform("t.typowner"),
            not_extension("pg_type", "t"),
            not_platform("t.typowner"),
        ))?
    {
        lines.push(r.text("line").to_string());
    }

    // Collations: what decides how text sorts and compares, which the server's library version
    // aside, so that an upgrade of it is no drift.
    for r in reads
        .rows(format!(
            "select format('collation %I.%I provider=%s deterministic=%s', n.nspname, c.collname, c.collprovider, c.collisdeterministic)
              || coalesce(' collate=' || nullif(c.collcollate, ''), '') || coalesce(' ctype=' || nullif(c.collctype, ''), '')
              || coalesce(' locale=' || coalesce(to_jsonb(c) ->> 'colllocale', to_jsonb(c) ->> 'colliculocale'), '')
              || coalesce(' rules=' || (to_jsonb(c) ->> 'collicurules'), '') as line
            from pg_collation c join pg_namespace n on n.oid = c.collnamespace where {ns} and {} and {}",
            not_extension("pg_collation", "c"),
            not_platform("c.collowner")
        ))?
    {
        lines.push(r.text("line").to_string());
    }

    // Foreign-data wrappers, with their functions and options; event triggers, with what fires them.
    for r in reads
        .rows(format!(
            "select format('foreign data wrapper %I handler=%s validator=%s', w.fdwname, w.fdwhandler::regproc, w.fdwvalidator::regproc)
              || coalesce(' options (' || (select string_agg(o, ', ' order by o) from unnest(w.fdwoptions) o) || ')', '') as line
            from pg_foreign_data_wrapper w where {} and {}
            union all select format('event trigger %I on %s tags=(%s) function=%s enabled=%s', et.evtname, et.evtevent,
              coalesce((select string_agg(t, ', ' order by t) from unnest(et.evttags) t), ''), et.evtfoid::regprocedure, et.evtenabled)
            from pg_event_trigger et where {} and {}",
            not_extension("pg_foreign_data_wrapper", "w"),
            not_platform("w.fdwowner"),
            not_extension("pg_event_trigger", "et"),
            not_platform("et.evtowner")
        ))?
    {
        lines.push(r.text("line").to_string());
    }

    // Foreign servers, with their wrapper and options.
    for r in reads
        .rows(format!(
            "select format('server %I wrapper=%I', s.srvname, w.fdwname) || coalesce(' type=' || s.srvtype, '') || coalesce(' version=' || s.srvversion, '')
              || coalesce(' options (' || (select string_agg(o, ', ' order by o) from unnest(s.srvoptions) o) || ')', '') as line
            from pg_foreign_server s join pg_foreign_data_wrapper w on w.oid = s.srvfdw where {}",
            not_platform("s.srvowner")
        ))?
    {
        lines.push(r.text("line").to_string());
    }

    // Every other kind of object, by name alone: its definition is not read, but an object one side
    // has and the other lacks is still a difference rather than a silent match.
    let others = [
        ("pg_operator", "oprnamespace", "oprowner"),
        ("pg_opclass", "opcnamespace", "opcowner"),
        ("pg_opfamily", "opfnamespace", "opfowner"),
        ("pg_conversion", "connamespace", "conowner"),
        ("pg_ts_config", "cfgnamespace", "cfgowner"),
        ("pg_ts_dict", "dictnamespace", "dictowner"),
    ];
    let mut kinds: Vec<String> = others
        .iter()
        .map(|(table, nsp, owner)| {
            format!(
                "select '{table}'::regclass as classid, x.oid as objid from {table} x join pg_namespace n on n.oid = x.{nsp} where {ns} and {} and {}",
                not_extension(table, "x"),
                not_platform(&format!("x.{owner}"))
            )
        })
        .collect();
    let user_casts = user_cast(dsql, "x");
    kinds.push(format!("select 'pg_cast'::regclass, x.oid from pg_cast x where {user_casts} and {}", not_extension("pg_cast", "x")));
    for r in reads
        .rows(format!("select 'object ' || o.type || ' ' || o.identity || ' (definition not compared)' as line from ({}) k, lateral pg_identify_object(k.classid, k.objid, 0) o", kinds.join(" union all ")))?
    {
        lines.push(r.text("line").to_string());
    }

    // Owners: what a view, a security definer function and row-level security are checked as. An
    // object a migration made is its runner's, so only one owned by another role has a line, and
    // a database built by one role compares with shadows built by another, whoever reads it.
    // `public` owned by the runner that owns the database is a new database's `public`, which
    // `pg_database_owner` owns: Postgres 14 and older made it the bootstrap superuser's, and some
    // platforms give it to the role they hand out.
    let runner = runner();
    let owner = format!(
        "case when k.classid = 'pg_namespace'::regclass and o.identity = 'public' and k.owner = {runner} and k.owner = (select datdba from pg_database where datname = current_database()) then coalesce(to_regrole('pg_database_owner')::oid, k.owner) else k.owner end"
    );
    for r in reads.rows(format!("select format('owner %s is %I (%s)', o.identity, pg_get_userbyid({owner}), o.type) as line from ({}) k, lateral pg_identify_object(k.classid, k.objid, 0) o where {owner} <> {runner}", owned_objects()))? {
        lines.push(r.text("line").to_string());
    }

    // Default privileges, a line per grant, as the statements that make them.
    for statement in crate::db::default_privileges_of(reads.rows(crate::db::default_privileges_read())?) {
        if let Some(rest) = statement.strip_prefix("alter ") {
            lines.push(rest.to_string());
        }
    }
    // A statistics object's own target, a foreign table column's options for its wrapper, and
    // what a migration made depend on an extension, which goes with it.
    for r in reads
        .rows(format!(
            "select 'statistics target ' || format('%I.%I', n.nspname, x.stxname) || ' ' || x.stxstattarget as line from pg_statistic_ext x join pg_namespace n on n.oid = x.stxnamespace where coalesce(x.stxstattarget::int, -1) <> -1 and {ns} and {kept_x}
            union all select 'wrapper options ' || format('%I.%I.%I', n.nspname, c.relname, a.attname) || ' ' || array_to_string(a.attfdwoptions, ',') from pg_attribute a join pg_class c on c.oid = a.attrelid join pg_namespace n on n.oid = c.relnamespace
              where c.relkind = 'f' and a.attnum > 0 and a.attfdwoptions is not null and {ns}
            union all select 'depends ' || o.type || ' ' || o.identity || ' on extension ' || format('%I', x.extname) from pg_depend d join pg_extension x on x.oid = d.refobjid, lateral pg_identify_object(d.classid, d.objid, 0) o
              where d.deptype = 'x' and d.refclassid = 'pg_extension'::regclass
            union all select 'identity sequence ' || format('%I.%I.%I', n.nspname, tc.relname, a.attname) || ' ' || case sc.relpersistence when 'u' then 'unlogged' else 'logged' end
            from pg_depend sd join pg_class sc on sc.oid = sd.objid join pg_class tc on tc.oid = sd.refobjid join pg_namespace n on n.oid = tc.relnamespace join pg_attribute a on a.attrelid = tc.oid and a.attnum = sd.refobjsubid
              where sd.classid = 'pg_class'::regclass and sd.refclassid = 'pg_class'::regclass and sd.deptype = 'i' and sc.relkind = 'S' and sc.relpersistence <> tc.relpersistence and {ns}"
        ))?
    {
        lines.push(r.text("line").to_string());
    }
    // Privileges granted or revoked on what an extension made, since it made it.
    for r in reads.rows(extension_member_privileges())? {
        lines.push(format!("{EXTENSION_GRANT}{} {} {}", privilege_target(r.text("type")), r.text("identity"), r.text("privileges")));
    }
    Ok(lines)
}

/// An identity column's sequence options where they aren't the defaults, as `generated … as
/// identity (…)` writes them, or null: SQL for the column whose `pg_attribute` row is `att`.
/// An extended statistics object's definition with its columns as a set: the server writes them in
/// the table's order of its columns, which a table that starts inheriting keeps otherwise.
pub(crate) fn statistics_def(def: &str) -> String {
    let Some((head, rest)) = def.split_once(" ON ") else { return def.to_string() };
    let Some((list, tail)) = rest.rsplit_once(" FROM ") else { return def.to_string() };
    let (mut items, mut item, mut depth, mut quoted) = (Vec::new(), String::new(), 0, false);
    for ch in list.chars().chain([',']) {
        match ch {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                items.push(std::mem::take(&mut item).trim().to_string());
                continue;
            }
            _ => {}
        }
        item.push(ch);
    }
    items.sort();
    format!("{head} ON {} FROM {tail}", items.join(", "))
}

pub(crate) fn identity_options(att: &str) -> String {
    format!(
        "(select nullif(concat_ws(' ',
            case when s.seqstart <> case when s.seqincrement > 0 then s.seqmin else s.seqmax end then 'start with ' || s.seqstart end,
            case when s.seqincrement <> 1 then 'increment by ' || s.seqincrement end,
            case when s.seqmin <> case when s.seqincrement > 0 then 1 else case s.seqtypid when 'int2'::regtype then -32768 when 'int4'::regtype then -2147483648 else -9223372036854775808 end end then 'minvalue ' || s.seqmin end,
            case when s.seqmax <> case when s.seqincrement < 0 then -1 else case s.seqtypid when 'int2'::regtype then 32767 when 'int4'::regtype then 2147483647 else 9223372036854775807 end end then 'maxvalue ' || s.seqmax end,
            case when s.seqcache <> 1 then 'cache ' || s.seqcache end,
            case when s.seqcycle then 'cycle' end), '')
          from pg_depend d join pg_sequence s on s.seqrelid = d.objid
          where d.classid = 'pg_class'::regclass and d.refclassid = 'pg_class'::regclass and d.refobjid = {att}.attrelid and d.refobjsubid = {att}.attnum and d.deptype = 'i')"
    )
}

/// An aggregate's options as `create aggregate` writes them, every one the server keeps: SQL that
/// gives them as one string for the aggregate whose `pg_proc` row is `proc`.
pub(crate) fn aggregate_options(proc: &str) -> String {
    let modify = |column: &str| format!("case {column} when 'r' then 'read_only' when 's' then 'shareable' else 'read_write' end");
    format!(
        "select concat_ws(', ', 'sfunc = ' || format('%s', a.aggtransfn::regproc), 'stype = ' || format_type(a.aggtranstype, null),
            case when a.aggtransspace <> 0 then 'sspace = ' || a.aggtransspace end,
            case when a.aggfinalfn <> 0 then 'finalfunc = ' || format('%s', a.aggfinalfn::regproc) end,
            case when a.aggfinalextra then 'finalfunc_extra' end,
            case when a.aggfinalfn <> 0 then 'finalfunc_modify = ' || {} end,
            case when a.aggcombinefn <> 0 then 'combinefunc = ' || format('%s', a.aggcombinefn::regproc) end,
            case when a.aggserialfn <> 0 then 'serialfunc = ' || format('%s', a.aggserialfn::regproc) end,
            case when a.aggdeserialfn <> 0 then 'deserialfunc = ' || format('%s', a.aggdeserialfn::regproc) end,
            case when a.agginitval is not null then 'initcond = ' || quote_literal(a.agginitval) end,
            case when a.aggmtransfn <> 0 then 'msfunc = ' || format('%s', a.aggmtransfn::regproc) end,
            case when a.aggminvtransfn <> 0 then 'minvfunc = ' || format('%s', a.aggminvtransfn::regproc) end,
            case when a.aggmtranstype <> 0 then 'mstype = ' || format_type(a.aggmtranstype, null) end,
            case when a.aggmtransspace <> 0 then 'msspace = ' || a.aggmtransspace end,
            case when a.aggmfinalfn <> 0 then 'mfinalfunc = ' || format('%s', a.aggmfinalfn::regproc) end,
            case when a.aggmfinalextra then 'mfinalfunc_extra' end,
            case when a.aggmfinalfn <> 0 then 'mfinalfunc_modify = ' || {} end,
            case when a.aggminitval is not null then 'minitcond = ' || quote_literal(a.aggminitval) end,
            case when a.aggsortop <> 0 then 'sortop = ' || (select format('operator(%I.%s)', sn.nspname, so.oprname) from pg_operator so join pg_namespace sn on sn.oid = so.oprnamespace where so.oid = a.aggsortop) end,
            case {proc}.proparallel when 's' then 'parallel = safe' when 'r' then 'parallel = restricted' end,
            case when a.aggkind = 'h' then 'hypothetical' end)
          from pg_aggregate a where a.aggfnoid = {proc}.oid",
        modify("a.aggfinalmodify"),
        modify("a.aggmfinalmodify")
    )
}

/// What a Postgres schema holds that Reylo reads by name alone, so that a change to its definition is
/// never seen, or doesn't read at all, so that nothing of it is: each a line a person reads, the
/// object and which of the two. `writes` is whether the command writes a change from `schema.sql`
/// (`migrate new`, `db push`), whose lines also say what that change leaves out. None on the other
/// databases, whose every kind is read.
pub async fn unmodeled(db: &mut Db, writes: bool) -> Result<Vec<String>, Error> {
    if db.dialect() == Dialect::Mysql {
        return mysql_unmodeled(db).await;
    }
    if db.dialect() != Dialect::Postgres {
        return Ok(vec![]);
    }
    let ns = user_ns();
    let user_casts = user_cast(db.is_dsql(), "x");
    let made_with = |table: &str| format!("not exists (select 1 from pg_depend dep where dep.classid = '{table}'::regclass and dep.objid = x.oid and dep.deptype = 'i')");
    let in_ns = |table: &str, nsp: &str, owner: &str| format!("select '{table}'::regclass as classid, x.oid as objid from {table} x join pg_namespace n on n.oid = x.{nsp} where {ns} and {} and {}", not_extension(table, "x"), not_platform(&format!("x.{owner}")));
    let by_name = [
        in_ns("pg_operator", "oprnamespace", "oprowner"),
        in_ns("pg_opclass", "opcnamespace", "opcowner"),
        in_ns("pg_opfamily", "opfnamespace", "opfowner"),
        in_ns("pg_conversion", "connamespace", "conowner"),
        in_ns("pg_ts_config", "cfgnamespace", "cfgowner"),
        in_ns("pg_ts_dict", "dictnamespace", "dictowner"),
        format!("select 'pg_cast'::regclass as classid, x.oid as objid from pg_cast x where {user_casts} and {} and {}", not_extension("pg_cast", "x"), made_with("pg_cast")),
    ];
    let not_read = [
        format!("select 'pg_ts_parser'::regclass as classid, x.oid as objid from pg_ts_parser x join pg_namespace n on n.oid = x.prsnamespace where {ns} and {}", not_extension("pg_ts_parser", "x")),
        format!("select 'pg_ts_template'::regclass, x.oid from pg_ts_template x join pg_namespace n on n.oid = x.tmplnamespace where {ns} and {}", not_extension("pg_ts_template", "x")),
        format!("select 'pg_language'::regclass, x.oid from pg_language x where x.oid >= 16384 and {}", not_extension("pg_language", "x")),
        format!("select 'pg_transform'::regclass, x.oid from pg_transform x where {}", not_extension("pg_transform", "x")),
        format!("select 'pg_am'::regclass, x.oid from pg_am x where x.oid >= 16384 and {}", not_extension("pg_am", "x")),
        // The view, which every role may read; the table under it is a superuser's alone.
        format!("select 'pg_user_mapping'::regclass, x.umid from pg_user_mappings x join pg_foreign_server s on s.oid = x.srvid where {}", not_platform("s.srvowner")),
    ];
    let mut out = Vec::new();
    for (queries, why) in [(&by_name[..], "read by name only"), (&not_read[..], "not read")] {
        let sql = format!("select o.type || ' ' || o.identity as what from ({}) k, lateral pg_identify_object(k.classid, k.objid, 0) o order by 1", queries.join(" union all "));
        out.extend(db.rows(&sql).await?.iter().map(|r| format!("{}: {why}", r.text("what"))));
    }
    // TimescaleDB's hypertables: the table is read, but not what makes it one (`create_hypertable`, its
    // dimensions and chunk interval), so a migration written from schema.sql makes a plain table.
    let timescale = db.rows("select to_regclass('timescaledb_information.hypertables')::text as v").await?;
    if timescale.first().and_then(|r| r.get("v")).is_some() {
        let hypertables = r"select format('hypertable %I.%I', hypertable_schema, hypertable_name) as what from timescaledb_information.hypertables where hypertable_schema not like '\_timescaledb%' order by 1";
        // What makes one is a migration's call, which a check of the migrations already written runs
        // as they wrote it: only a change written from schema.sql would leave it out.
        let why = if writes { ": not read, so a migration written from schema.sql makes a plain table: call create_hypertable in it" } else { ": not read" };
        out.extend(db.rows(hypertables).await?.iter().map(|r| format!("{}{why}", r.text("what"))));
    }
    // Security labels.
    let labels = format!(
        "select format('security label on %s %s', l.objtype, l.objname) as what from pg_seclabels l join pg_namespace n on n.oid = l.objnamespace where {ns} and {} order by 1",
        not_platform_schema("n")
    );
    out.extend(db.rows(&labels).await?.iter().map(|r| format!("{}: not read", r.text("what"))));
    Ok(out)
}

/// What a MySQL database holds that no migration Reylo writes keeps: a routine, trigger or event
/// made under another sql_mode than the server's (a session's own, as a dump sets one before
/// each), which it runs under (a migration file holds one statement that commits, so it can't set
/// the mode for it), and an index whose keys are disabled.
async fn mysql_unmodeled(db: &mut Db) -> Result<Vec<String>, Error> {
    let tools = mysql_tool_tables(db).await?;
    let (routines, events) = (mysql_project_routine(), mysql_project_event());
    let sql = format!(
        "select lower(routine_type) as kind, routine_name as name, sql_mode as mode from information_schema.routines where routine_schema = database() and sql_mode <> @@global.sql_mode and {routines}
        union all select 'trigger', trigger_name, sql_mode from information_schema.triggers where trigger_schema = database() and sql_mode <> @@global.sql_mode and {}
        union all select 'event', event_name, sql_mode from information_schema.events where event_schema = database() and sql_mode <> @@global.sql_mode and {events}
        order by 1, 2",
        mysql_project_trigger(&tools)
    );
    let mut out: Vec<String> = db.rows(&sql).await?.iter().map(|r| format!("{} {}: made under sql_mode '{}', which a migration doesn't set", r.text("kind"), r.text("name"), r.text("mode"))).collect();
    let disabled = format!("select distinct table_name as t, index_name as i from information_schema.statistics where table_schema = database() and comment = 'disabled' and {} order by 1, 2", mysql_project("table_name", &tools));
    out.extend(db.rows(&disabled).await?.iter().map(|r| format!("index {} on {}: its keys are disabled (alter table … disable keys)", r.text("i"), r.text("t"))));
    Ok(out)
}

/// The role that runs the migrations, which owns what they make: the owner of Reylo's history table,
/// whoever reads the catalog, so that a deploy by one role and a repair by another read alike; and
/// on a database with no history yet (a shadow), the role connected.
pub(crate) fn runner() -> String {
    format!("coalesce((select h.relowner from pg_class h where h.relname = '{HISTORY_TABLE}' and h.relkind = 'r' order by h.oid limit 1), (select oid from pg_roles where rolname = current_user))")
}

/// The objects whose owner is compared, each `classid, objid, owner`: relations (but indexes, which
/// take their table's), routines (but those made with a range type), types (but arrays and a
/// relation's own row type), schemas, collations, publications and foreign servers; none an
/// extension or a platform owns, and no history table's or another tool's.
pub(crate) fn owned_objects() -> String {
    let ns = user_ns();
    let kept_x = on_a_kept_table("x");
    [
        // A sequence a column owns (`serial`) has its table's owner, and moves with it; a partition
        // has an owner of its own.
        format!("select 'pg_class'::regclass as classid, c.oid as objid, c.relowner as owner from pg_class c join pg_namespace n on n.oid = c.relnamespace where c.relkind in ('r', 'p', 'v', 'm', 'f', 'S', 'c') and {} and {ns} and {} and {} and not (c.relkind = 'S' and exists (select 1 from pg_depend dep where dep.classid = 'pg_class'::regclass and dep.objid = c.oid and dep.refclassid = 'pg_class'::regclass and dep.deptype in ('a', 'i')))", pg_not_history("c"), not_extension("pg_class", "c"), project_relation("c", "n")),
        format!("select 'pg_proc'::regclass, p.oid, p.proowner from pg_proc p join pg_namespace n on n.oid = p.pronamespace where {ns} and {} and {} and not exists (select 1 from pg_depend dep where dep.classid = 'pg_proc'::regclass and dep.objid = p.oid and dep.deptype = 'i')", not_extension("pg_proc", "p"), not_platform("p.proowner")),
        format!("select 'pg_type'::regclass, t.oid, t.typowner from pg_type t join pg_namespace n on n.oid = t.typnamespace where t.typtype in ('b', 'd', 'e', 'r') and t.typcategory <> 'A' and {ns} and {} and {} and not exists (select 1 from pg_depend dep where dep.classid = 'pg_type'::regclass and dep.objid = t.oid and dep.deptype = 'i')", not_extension("pg_type", "t"), not_platform("t.typowner")),
        format!("select 'pg_namespace'::regclass, n.oid, n.nspowner from pg_namespace n where {ns} and {} and {} and {}", not_extension("pg_namespace", "n"), not_platform_schema("n"), pg_not_history_schema("n")),
        format!("select 'pg_collation'::regclass, c.oid, c.collowner from pg_collation c join pg_namespace n on n.oid = c.collnamespace where {ns} and {} and {}", not_extension("pg_collation", "c"), not_platform("c.collowner")),
        format!("select 'pg_publication'::regclass, p.oid, p.pubowner from pg_publication p where {} and not {}", not_platform("p.pubowner"), pg_tool_publication("p")),
        format!("select 'pg_foreign_server'::regclass, s.oid, s.srvowner from pg_foreign_server s where {}", not_platform("s.srvowner")),
        format!("select 'pg_foreign_data_wrapper'::regclass, w.oid, w.fdwowner from pg_foreign_data_wrapper w where {} and {}", not_extension("pg_foreign_data_wrapper", "w"), not_platform("w.fdwowner")),
        format!("select 'pg_event_trigger'::regclass, et.oid, et.evtowner from pg_event_trigger et where {} and {}", not_extension("pg_event_trigger", "et"), not_platform("et.evtowner")),
        format!("select 'pg_statistic_ext'::regclass, x.oid, x.stxowner from pg_statistic_ext x join pg_namespace n on n.oid = x.stxnamespace where {ns} and {kept_x} and {}", not_platform("x.stxowner")),
    ]
    .join(" union all ")
}

// ---------------------------------------------------------------------------------------------
// MySQL, from information_schema, with the database's own name taken out of the definitions that
// carry it (a view's body names its tables with their database).

async fn mysql(db: &mut Db) -> Result<Vec<String>, Error> {
    // SHOW CREATE TABLE and SHOW CREATE VIEW quote names by the session's settings, in double quotes
    // under ANSI_QUOTES and not at all where sql_quote_show_create is off, so the schema is read
    // without the one and with the other, and the session's own are put back on every path. They are
    // read with the server's largest packet, which bounds a query of many reads, and the tables left
    // out, which every read after names, in one wait on the network.
    let (session, tools) = in_flights(db, &[], &[], MYSQL_LEAST_PACKET, |reads| {
        let session = reads.rows("select @@session.sql_mode as mode, @@session.sql_quote_show_create as quote, @@max_allowed_packet as packet")?;
        Ok((session, mysql_tool_tables_in(reads)?))
    })
    .await?;
    let (mode, quote) = session.first().map(|r| (r.text("mode").to_string(), r.flag("quote"))).unwrap_or_default();
    let packet = session.first().and_then(|r| r.text("packet").parse::<usize>().ok()).unwrap_or(MYSQL_LEAST_PACKET);
    let plain: Vec<&str> = mode.split(',').filter(|m| !m.is_empty() && !matches!(*m, "ANSI_QUOTES" | "ANSI")).collect();
    let unquoted = plain.len() != mode.split(',').filter(|m| !m.is_empty()).count();
    let (mut pin, mut restore) = (Vec::new(), Vec::new());
    if unquoted {
        pin.push(format!("set session sql_mode = {}", literal(&plain.join(","))));
        restore.push(format!("set session sql_mode = {}", literal(&mode)));
    }
    if !quote {
        pin.push("set session sql_quote_show_create = 1".to_string());
        restore.push("set session sql_quote_show_create = 0".to_string());
    }
    // Half the packet, for the protocol's own bytes around the text.
    in_flights(db, &pin, &restore, (packet / 2).max(MYSQL_LEAST_PACKET), |reads| mysql_lines(reads, &tools)).await
}

/// The smallest packet a MySQL server may be set to take, and so the most a query of several reads
/// holds before the server's own limit is read.
const MYSQL_LEAST_PACKET: usize = 1024;

/// The catalog lines of a MySQL schema, read in a session whose quoting [`mysql`] has set.
fn mysql_lines(reads: &mut Reads, tools: &[String]) -> Result<Vec<String>, Error> {
    let name = reads.rows("select database() as name")?.first().map(|r| r.text("name").to_string()).unwrap_or_default();
    let strip = |s: &str| s.replace(&format!("`{name}`."), "").replace(&format!("{name}."), "");
    let kept = mysql_project("table_name", tools);
    let mut lines = Vec::new();

    for r in reads
        .rows(format!(
            "select table_name as name, table_type as type, engine as engine, table_collation as collation, create_options as options, table_comment as comment
            from information_schema.tables where table_schema = database() and {kept}"
        ))?
    {
        if r.text("type") == "VIEW" {
            lines.push(format!("view {}", r.text("name")));
            continue;
        }
        let mut line = format!("table {} engine={} collate={}", r.text("name"), r.text("engine"), r.text("collation"));
        if !r.text("options").is_empty() {
            line += &format!(" options={}", r.text("options"));
        }
        lines.push(line);
        if !r.text("comment").is_empty() {
            lines.push(format!("comment {} {}", r.text("name"), json(r.text("comment"))));
        }
    }

    for r in reads
        .rows(format!(
            "select table_name as t, column_name as c, column_type as type, is_nullable as nullable, column_default as def, extra as extra,
              character_set_name as charset, collation_name as collation, generation_expression as gen, column_comment as comment, srs_id as srs
            from information_schema.columns where table_schema = database() and {kept}"
        ))?
    {
        let mut parts = vec![format!("column {}.{} {}", r.text("t"), r.text("c"), r.text("type")), if r.text("nullable") == "YES" { "null".into() } else { "not null".into() }];
        if let Some(def) = r.get("def") {
            parts.push(format!("default {}", json(def)));
        }
        if !r.text("extra").is_empty() {
            parts.push(r.text("extra").to_lowercase());
        }
        if !r.text("gen").is_empty() {
            parts.push(format!("as ({})", strip(r.text("gen"))));
        }
        if let Some(collation) = r.get("collation") {
            parts.push(format!("collate {collation}"));
        }
        if !r.text("comment").is_empty() {
            lines.push(format!("comment {}.{} {}", r.text("t"), r.text("c"), json(r.text("comment"))));
        }
        if let Some(srs) = r.get("srs") {
            parts.push(format!("srid {srs}"));
        }
        lines.push(parts.join(" "));
    }

    let mut indexes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in reads
        .rows(format!(
            "select table_name as t, index_name as i, non_unique as nonunique, seq_in_index as seq, column_name as col, sub_part as sub,
              collation as coll, expression as expr, index_type as type, is_visible as visible, index_comment as comment
            from information_schema.statistics where table_schema = database() and {kept} order by table_name, index_name, seq_in_index"
        ))?
    {
        let key = format!(
            "index {}.{} {}{}{}",
            r.text("t"),
            r.text("i"),
            if r.text("nonunique") != "0" { "" } else { "unique " },
            r.text("type"),
            if r.text("visible") == "NO" { " invisible" } else { "" }
        ) + &r.get("comment").filter(|c| !c.is_empty()).map(|c| format!(" comment {c:?}")).unwrap_or_default();
        let part = format!(
            "{}{}{}",
            r.get("col").map(String::from).unwrap_or_else(|| format!("({})", fold_names(&strip(r.text("expr"))))),
            r.get("sub").map(|s| format!("({s})")).unwrap_or_default(),
            if r.text("coll") == "D" { " desc" } else { "" }
        );
        indexes.entry(key).or_default().push(part);
    }
    for (key, parts) in indexes {
        lines.push(format!("{key} ({})", parts.join(", ")));
    }

    let mut fks: BTreeMap<String, (Vec<String>, Vec<String>, String, String, String)> = BTreeMap::new();
    for r in reads
        .rows(format!(
            "select k.table_name as t, k.constraint_name as n, k.column_name as col, k.referenced_table_name as ref, k.referenced_column_name as refcol,
              rc.update_rule as upd, rc.delete_rule as del
            from information_schema.key_column_usage k join information_schema.referential_constraints rc
              on rc.constraint_schema = k.constraint_schema and rc.constraint_name = k.constraint_name and rc.table_name = k.table_name
            where k.table_schema = database() and k.referenced_table_name is not null and {} order by k.table_name, k.constraint_name, k.ordinal_position",
            mysql_project("k.table_name", &tools)
        ))?
    {
        let fk = fks.entry(format!("{} {}", r.text("t"), r.text("n"))).or_insert_with(|| (vec![], vec![], r.text("ref").into(), r.text("upd").into(), r.text("del").into()));
        fk.0.push(r.text("col").into());
        fk.1.push(r.text("refcol").into());
    }
    for (key, (cols, refs, table, update, delete)) in fks {
        lines.push(format!("foreign key {key} ({}) references {table} ({}) on update {update} on delete {delete}", cols.join(", "), refs.join(", ")));
    }

    for r in reads
        .rows(format!(
            "select tc.table_name as t, tc.constraint_name as n, cc.check_clause as clause, tc.enforced as enforced
            from information_schema.table_constraints tc join information_schema.check_constraints cc
              on cc.constraint_schema = tc.constraint_schema and cc.constraint_name = tc.constraint_name
            where tc.table_schema = database() and tc.constraint_type = 'CHECK' and {}",
            mysql_project("tc.table_name", &tools)
        ))?
    {
        lines.push(format!("check {} {} {}{}", r.text("t"), r.text("n"), strip(r.text("clause")), if r.text("enforced") == "NO" { " not enforced" } else { "" }));
    }

    // No definer is read: it is the account that made the object, which differs between the
    // databases the same migrations build (a deploy's account, a developer's) where nothing else does,
    // and MySQL has no owner to read it against, as Postgres's owners are read against the history
    // table's. Whether an object runs as its definer or its invoker is read.
    // A view's body is read as its own statement writes it, which MySQL writes alike however the
    // view was written: `view_definition` keeps a comma join as `from a join b`, where the same view
    // made from its statement reads `from (a join b)`.
    lines.extend(mysql_views(reads, tools, &strip)?);

    // Each routine's parameters are read in a query of their own and joined here, not in a
    // subquery correlated with the routines: Vitess, which PlanetScale's MySQL runs behind, plans
    // that subquery apart from its outer query and refuses it ("query arguments missing for
    // r_routine_schema").
    let mut params: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for p in reads
        .rows(
            "select specific_name as routine, parameter_mode as pmode, parameter_name as pname, dtd_identifier as ptype, character_set_name as pcharset
            from information_schema.parameters where specific_schema = database() and ordinal_position > 0 order by specific_name, ordinal_position",
        )?
    {
        // As `concat_ws(' ', …)` joins them: a null part is left out. A string's character set is
        // no part of its type there.
        let charset = p.get("pcharset").map(|c| format!("charset {c}"));
        let text = [p.get("pmode"), p.get("pname"), p.get("ptype"), charset.as_deref()].into_iter().flatten().collect::<Vec<_>>().join(" ");
        params.entry(p.text("routine").to_string()).or_default().push(text);
    }
    for r in reads
        .rows(format!(
            "select routine_name as n, specific_name as routine, routine_type as type, dtd_identifier as ret, character_set_name as charset, routine_definition as def, is_deterministic as det,
              sql_data_access as access, security_type as sec, routine_comment as comment
            from information_schema.routines where routine_schema = database() and {}",
            mysql_project_routine()
        ))?
    {
        if !r.text("comment").is_empty() {
            lines.push(format!("comment {} {} {}", r.text("type").to_lowercase(), r.text("n"), json(r.text("comment"))));
        }
        lines.push(format!(
            "{} {}({}){} {} {} security={} as {}",
            r.text("type").to_lowercase(),
            r.text("n"),
            params.get(r.text("routine")).map(|p| p.join(", ")).unwrap_or_default(),
            r.get("ret").map(|t| format!(" returns {t}{}", r.get("charset").map(|c| format!(" charset {c}")).unwrap_or_default())).unwrap_or_default(),
            if r.text("det") == "YES" { "deterministic" } else { "not deterministic" },
            r.text("access"),
            r.text("sec"),
            strip(r.text("def"))
        ));
    }

    for r in reads
        .rows(format!(
            "select trigger_name as n, event_manipulation as ev, event_object_table as t, action_statement as body, action_timing as timing, action_order as ord
            from information_schema.triggers where trigger_schema = database() and {}",
            mysql_project_trigger(&tools)
        ))?
    {
        lines.push(format!("trigger {} {} {} on {} order={} {}", r.text("n"), r.text("timing"), r.text("ev"), r.text("t"), r.text("ord"), strip(r.text("body"))));
    }

    // Recurring events, without the start the server fills in as each is made, which no two
    // databases share. A one-time event is left out: once it fires, the server drops it, or
    // disables it, as it was told to, and its time, resolved as it is made, differs between two
    // replays of one `at current_timestamp + interval 1 day`.
    for r in reads
        .rows(
            format!("select event_name as n, event_type as type, interval_value as every, interval_field as unit, ends as ends, on_completion as completion, status as status, event_definition as body, event_comment as comment
            from information_schema.events where event_schema = database() and event_type <> 'ONE TIME' and {}", mysql_project_event()),
        )?
    {
        let every = r.get("every").map(|v| format!(" every {v} {}", r.text("unit"))).unwrap_or_default();
        let ends = r.get("ends").map(|e| format!(" ends {e}")).unwrap_or_default();
        lines.push(format!("event {} {}{every}{ends} on completion {} {} do {}", r.text("n"), r.text("type").to_lowercase(), r.text("completion").to_lowercase(), r.text("status").to_lowercase(), strip(r.text("body"))));
        if !r.text("comment").is_empty() {
            lines.push(format!("comment event {} {}", r.text("n"), json(r.text("comment"))));
        }
    }

    // Partitioning: each table's scheme, and each partition as a child of its table, which, like a
    // Postgres partition, is data where it was made at run time (a month's partition a job adds).
    let mut schemes: BTreeMap<String, String> = BTreeMap::new();
    let mut parts: BTreeMap<(String, String), (String, Vec<String>)> = BTreeMap::new();
    for r in reads
        .rows(format!(
            "select table_name as t, partition_name as p, subpartition_name as sp, partition_method as method, partition_expression as expr,
              subpartition_method as submethod, subpartition_expression as subexpr, partition_description as bound
            from information_schema.partitions where table_schema = database() and partition_name is not null and {kept}
            order by table_name, partition_ordinal_position, subpartition_ordinal_position"
        ))?
    {
        let t = r.text("t").to_string();
        let sub = r.get("submethod").map(|m| format!(" subpartition by {m} ({})", fold_names(&strip(r.text("subexpr"))))).unwrap_or_default();
        schemes.insert(t.clone(), format!("partitioning {t} by {} ({}){sub}", r.text("method"), fold_names(&strip(r.text("expr")))));
        let bound = r.get("bound").map(|b| format!(" values {b}")).unwrap_or_default();
        let entry = parts.entry((t, r.text("p").to_string())).or_insert_with(|| (bound, vec![]));
        if let Some(sp) = r.get("sp") {
            entry.1.push(sp.to_string());
        }
    }
    lines.extend(schemes.into_values());
    for ((t, p), (bound, subs)) in parts {
        let subs = if subs.is_empty() { String::new() } else { format!(" subpartitions ({})", subs.join(", ")) };
        lines.push(format!("table {t}.{p} partition of {t}{bound}{subs}"));
    }

    // What only a table's own statement shows: options MySQL keeps and information_schema leaves
    // out (a table's autoextend size and engine attributes; an index's comment, block size, parser
    // and engine attributes; a column's storage, format and engine attributes; a partitioning's key
    // algorithm, and each partition's comment and row limits).
    let tables: Vec<String> = reads
        .rows(format!("select table_name as t from information_schema.tables where table_schema = database() and table_type = 'BASE TABLE' and {kept}"))?
        .iter()
        .map(|r| r.text("t").to_string())
        .collect();
    for t in tables {
        let text = reads.rows(format!("show create table `{}`", t.replace('`', "``")))?.first().map(|r| r.text("Create Table").to_string()).unwrap_or_default();
        lines.extend(statement_options(&t, &text));
    }
    // Each privilege on a table, a view, a column or a routine, as `grant <its name> …` lines read;
    // where the account may not read them, a line that says so.
    let grants = mysql_grants_in(reads, tools)?;
    if grants.is_none() {
        lines.push(GRANTS_UNREAD.to_string());
    }
    for g in grants.unwrap_or_default() {
        let on = match (g.kind, &g.column) {
            ("table", Some(c)) => format!("{}.{c}", g.name),
            ("table", None) => g.name.clone(),
            (kind, _) => format!("{kind} {}", g.name),
        };
        lines.push(format!("grant {on} {} to {}", g.privilege, g.account()));
    }
    Ok(lines)
}

/// A privilege on one of a MySQL database's tables, views, columns or routines, granted to an
/// account: `grant update (email) on users to 'reader'@'%'`.
#[derive(Clone, Debug)]
pub(crate) struct MysqlGrant {
    pub user: String,
    pub host: String,
    /// `table` (a table's or a view's), `procedure` or `function`.
    pub kind: &'static str,
    pub name: String,
    pub column: Option<String>,
    /// As a statement writes it: `select`, `show view`, `alter routine`, `grant option`.
    pub privilege: String,
}

impl MysqlGrant {
    /// The account, as a statement names it.
    pub fn account(&self) -> String {
        format!("`{}`@`{}`", self.user.replace('`', "``"), self.host.replace('`', "``"))
    }

    /// The `grant` that gives it, or the `revoke` that takes it, its names written by `ident`.
    pub fn statement(&self, ident: &dyn Fn(&str) -> String, grant: bool) -> String {
        let column = self.column.as_deref().map(|c| format!(" ({})", ident(c))).unwrap_or_default();
        let on = if self.kind == "table" { ident(&self.name) } else { format!("{} {}", self.kind, ident(&self.name)) };
        let (verb, to) = if grant { ("grant", "to") } else { ("revoke", "from") };
        format!("{verb} {}{column} on {on} {to} {}", self.privilege, self.account())
    }
}

/// The privileges on the database's tables, views, columns and routines, from the server's
/// privilege tables, or None where the account reading may not read them, as an account with the
/// database's privileges alone may not: information_schema shows such an account its own privileges
/// only. Its own are left out, as an owner's are on Postgres, and so are those on the history
/// tables. A table's grant option is a privilege of its own, which a grant on one of its columns
/// may give.
pub(crate) async fn mysql_grants(db: &mut Db) -> Result<Option<Vec<MysqlGrant>>, Error> {
    in_flights(db, &[], &[], MYSQL_LEAST_PACKET, |reads| {
        let tools = mysql_tool_tables_in(reads)?;
        mysql_grants_in(reads, &tools)
    })
    .await
}

/// [`mysql_grants`], over a catalog's reads.
fn mysql_grants_in(reads: &mut Reads, tools: &[String]) -> Result<Option<Vec<MysqlGrant>>, Error> {
    // One read of the three tables: where the account may read none of them, or only some, they go
    // unread alike. Each text is cast to one character set, since the tables' collations differ (a
    // routine's name compares without case, a table's with it), which a union refuses: utf8mb4,
    // which holds every name, where the session's own (`character_set_connection`) may not.
    let Ok(rows) = reads.rows_last(
        "select cast(user as char character set utf8mb4) as u, cast(host as char character set utf8mb4) as h, 'table' as k, cast(table_name as char character set utf8mb4) as n, null as c, cast(table_priv as char character set utf8mb4) as p from mysql.tables_priv where db = database()
        union all select cast(user as char character set utf8mb4), cast(host as char character set utf8mb4), 'table', cast(table_name as char character set utf8mb4), cast(column_name as char character set utf8mb4), cast(column_priv as char character set utf8mb4) from mysql.columns_priv where db = database()
        union all select cast(user as char character set utf8mb4), cast(host as char character set utf8mb4), cast(lower(routine_type) as char character set utf8mb4), cast(routine_name as char character set utf8mb4), null, cast(proc_priv as char character set utf8mb4) from mysql.procs_priv where db = database()",
    ) else {
        return Ok(None);
    };
    let me = reads.rows("select current_user() as u")?.first().map(|r| r.text("u").to_string()).unwrap_or_default();
    let (my_user, my_host) = me.rsplit_once('@').unwrap_or((me.as_str(), ""));
    // A left-out table's privileges, and a left-out routine's, go with it.
    let fold = tools.is_empty() || reads.rows("select @@lower_case_table_names as l").ok().and_then(|rows| rows.first().map(|r| r.text("l") != "0")).unwrap_or(true);
    let exclude = crate::exclude::current();
    let mut out = Vec::new();
    for r in &rows {
        let (user, host, name) = (r.text("u"), r.text("h"), r.text("n"));
        if (user == my_user && host == my_host) || is_history(name) {
            continue;
        }
        let kind = match r.text("k") {
            "table" => "table",
            "procedure" => "procedure",
            _ => "function",
        };
        let left_out = match kind {
            "table" => tools.iter().any(|t| if fold { t.eq_ignore_ascii_case(name) } else { t == name }),
            "procedure" => exclude.procedures.iter().any(|p| crate::exclude::matches(p, name, true)),
            _ => exclude.functions.iter().any(|p| crate::exclude::matches(p, name, true)),
        };
        if left_out {
            continue;
        }
        for p in r.text("p").split(',').filter(|p| !p.is_empty()) {
            let privilege = if p.eq_ignore_ascii_case("grant") { "grant option".to_string() } else { p.to_ascii_lowercase() };
            out.push(MysqlGrant { user: user.into(), host: host.into(), kind, name: name.into(), column: r.get("c").map(String::from), privilege });
        }
    }
    Ok(Some(out))
}

/// The options of a MySQL table's `show create table` text that information_schema leaves out,
/// as lines.
fn statement_options(table: &str, text: &str) -> Vec<String> {
    use std::sync::LazyLock;
    static STRING: &str = r"'(?:[^'\\]|\\.|'')*'";
    static COLUMN: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(&format!(r"\b(STORAGE (?:DISK|MEMORY)|COLUMN_FORMAT (?:FIXED|DYNAMIC)|(?:SECONDARY_)?ENGINE_ATTRIBUTE {STRING})")).expect("a valid pattern"));
    static INDEX: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(&format!(r"\b(KEY_BLOCK_SIZE=\d+|WITH PARSER `[^`]+`|(?:SECONDARY_)?ENGINE_ATTRIBUTE {STRING})")).expect("a valid pattern"));
    static TABLE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(&format!(r"\b(AUTOEXTEND_SIZE=\d+|(?:SECONDARY_)?ENGINE_ATTRIBUTE={STRING}|TABLESPACE `[^`]+`|INSERT_METHOD=\w+|UNION=\([^)]*\)|CONNECTION={STRING})")).expect("a valid pattern"));
    // The algorithm of a key partitioning, which `show create table` writes in a version comment
    // of its own: `PARTITION BY KEY */ /*!50611 ALGORITHM = 1 */ /*!50100 (id)`.
    static ALGORITHM: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\b((?:SUB)?PARTITION BY (?:LINEAR )?KEY)(?:\s*\*/\s*/\*!\d+)?\s+(ALGORITHM = \d)").expect("a valid pattern"));
    static PARTITION: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^\(?\s*((?:SUB)?PARTITION) (`[^`]+`|\S+)").expect("a valid pattern"));
    static LIMITS: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(&format!(r"\b((?:MAX|MIN)_ROWS = \d+|COMMENT = {STRING})")).expect("a valid pattern"));
    let found = |re: &regex::Regex, line: &str| -> Vec<String> { re.captures_iter(line).map(|c| c[1].to_string()).collect() };
    let mut out = Vec::new();
    let mut body = true;
    // The partition the subpartitions that follow belong to, whose options go with it.
    let mut outer = String::new();
    for line in text.lines().skip(1) {
        let line = line.trim().trim_end_matches(',');
        if line.starts_with(')') {
            body = false;
            // A table in a file of its own reads as one with no tablespace, which it is.
            let options: Vec<String> = found(&TABLE, line).into_iter().filter(|o| o != "TABLESPACE `innodb_file_per_table`").collect();
            if !options.is_empty() {
                out.push(format!("table options {table} {}", options.join(" ")));
            }
        }
        if body {
            let name = line.split('`').nth(1).unwrap_or_default();
            if line.starts_with('`') {
                let options = found(&COLUMN, line);
                if !options.is_empty() {
                    out.push(format!("column options {table}.{name} {}", options.join(" ")));
                }
            } else if line.contains("KEY ") {
                let options = found(&INDEX, line);
                if !options.is_empty() {
                    out.push(format!("index options {table}.{} {}", if line.starts_with("PRIMARY") { "PRIMARY" } else { name }, options.join(" ")));
                }
            }
        } else {
            for c in ALGORITHM.captures_iter(line) {
                out.push(format!("partitioning options {table} {} {}", &c[1], &c[2]));
            }
            if let Some(c) = PARTITION.captures(line) {
                let name = c[2].replace('`', "");
                let limits = found(&LIMITS, line);
                if c[1].eq_ignore_ascii_case("PARTITION") {
                    outer = name.clone();
                    if !limits.is_empty() {
                        out.push(format!("partition options {table}.{name} {}", limits.join(" ")));
                    }
                } else if !limits.is_empty() {
                    out.push(format!("subpartition options {table}.{outer}.{name} {}", limits.join(" ")));
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// SQLite. The schema is the `create` text SQLite stores, which keeps the spelling it was written
// in, so it is rendered again token by token: names unquoted and lowercased (SQLite compares names
// without regard to case), keywords lowercased, one space between tokens, literals exact. A table's
// columns and constraints are split apart and compared as sets, since `alter table add column`
// appends to the text while a fresh `create table` writes the column in its place.

fn canonical_sqlite(tokens: &[Token]) -> String {
    let words: Vec<String> = tokens
        .iter()
        .map(|t| match t.kind {
            TokenKind::Quoted => {
                let inner = &t.text[1..t.text.len().saturating_sub(1).max(1)];
                inner.replace("\"\"", "\"").replace("``", "`").replace("]]", "]").to_ascii_lowercase()
            }
            TokenKind::Word => t.text.to_ascii_lowercase(),
            // One spelling of `<>` and `!=`, as Turso's engine writes it back.
            TokenKind::Symbol if t.text == "<>" => "!=".into(),
            _ => t.text.clone(),
        })
        .collect();
    let joined = sqlite_one_spelling(&words, tokens).join(" ");
    // ` , ` and ` ) ` lose the space before them and keep one after; `( `, ` .` and `. ` lose theirs.
    let mut out = String::with_capacity(joined.len());
    let chars: Vec<char> = joined.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ' ' && matches!(chars.get(i + 1), Some(',' | ')')) {
            out.push(chars[i + 1]);
            out.push(' ');
            i += if chars.get(i + 2) == Some(&' ') { 3 } else { 2 };
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out.replace("( ", "(").replace(" .", ".").replace(". ", ".").trim().to_string()
}

/// A statement's words with what SQLite and Turso's engine store two ways for one meaning in one
/// way: a `create`'s `if not exists`, which Turso's engine keeps for an index and a trigger and
/// SQLite drops, `==`, which it writes as `=`, and `is [not] distinct from`, which it writes as
/// `is not` and `is`.
fn sqlite_one_spelling(words: &[String], tokens: &[Token]) -> Vec<String> {
    let word = |k: usize, w: &str| tokens.get(k).is_some_and(|t| t.kind == TokenKind::Word) && words.get(k).is_some_and(|x| x == w);
    let guard = (word(0, "create")).then(|| (1..5).find(|&k| word(k, "if") && word(k + 1, "not") && word(k + 2, "exists"))).flatten();
    let mut out = Vec::with_capacity(words.len());
    let mut k = 0;
    while k < words.len() {
        if Some(k) == guard {
            k += 3;
            continue;
        }
        // `==`, which the lexer reads as two `=` side by side.
        if words[k] == "=" && words.get(k + 1).is_some_and(|w| w == "=") && tokens[k].kind == TokenKind::Symbol && tokens.get(k + 1).is_some_and(|t| t.kind == TokenKind::Symbol && t.start == tokens[k].end) {
            out.push("=".into());
            k += 2;
            continue;
        }
        if word(k, "is") && word(k + 1, "not") && word(k + 2, "distinct") && word(k + 3, "from") {
            out.push("is".into());
            k += 4;
            continue;
        }
        if word(k, "is") && word(k + 1, "distinct") && word(k + 2, "from") {
            out.extend(["is".to_string(), "not".to_string()]);
            k += 3;
            continue;
        }
        out.push(words[k].clone());
        k += 1;
    }
    out
}

const SQLITE_TABLE_CONSTRAINT: &[&str] = &["constraint", "primary", "unique", "check", "foreign"];

async fn sqlite(db: &mut Db) -> Result<Vec<String>, Error> {
    let mut lines = Vec::new();
    let rows = db.rows(&format!("select type, name, tbl_name as tbl, sql from sqlite_schema where {} and {NOT_TURSO_STORAGE}", sqlite_project("tbl_name"))).await?;
    let options: BTreeMap<String, Row> = db.rows("select name, strict, wr from pragma_table_list where schema = 'main'").await?.into_iter().map(|r| (r.text("name").to_string(), r)).collect();
    for r in rows {
        let Some(sql) = r.get("sql") else { continue };
        let tokens = tokenize(sql, Dialect::Sqlite);
        let kind = r.text("type");
        if kind != "table" {
            lines.push(format!("{kind} {} {}", r.text("name").to_ascii_lowercase(), canonical_sqlite(&tokens)));
            continue;
        }
        let name = r.text("name").to_ascii_lowercase();
        let option = options.get(r.text("name"));
        // A virtual table's module, which tables of one shape may differ in (`rtree`, `rtree_i32`).
        let words: Vec<String> = tokens.iter().filter(|t| t.kind == TokenKind::Word).take(6).map(|t| t.text.to_ascii_lowercase()).collect();
        let module = words.iter().position(|w| w == "using").filter(|_| words.get(1).is_some_and(|w| w == "virtual")).and_then(|k| words.get(k + 1)).map(|m| format!(" using {m}")).unwrap_or_default();
        lines.push(format!(
            "table {name}{}{}{module}",
            if option.is_some_and(|o| o.text("strict") == "1") { " strict" } else { "" },
            if option.is_some_and(|o| o.text("wr") == "1") { " without rowid" } else { "" }
        ));
        // The parts of the column list, at its top level.
        let open = tokens.iter().position(|t| t.text == "(").map_or(tokens.len(), |at| at + 1);
        let mut depth = 0;
        let mut part: Vec<Token> = Vec::new();
        let mut parts: Vec<Vec<Token>> = Vec::new();
        for t in &tokens[open..] {
            if t.text == "(" {
                depth += 1;
            }
            if t.text == ")" {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            if t.text == "," && depth == 0 {
                parts.push(std::mem::take(&mut part));
                continue;
            }
            part.push(t.clone());
        }
        if !part.is_empty() {
            parts.push(part);
        }
        for p in parts {
            let first = p[0].text.to_ascii_lowercase();
            if p[0].kind == TokenKind::Word && SQLITE_TABLE_CONSTRAINT.contains(&first.as_str()) {
                lines.push(format!("constraint {name} {}", canonical_sqlite(&p)));
            } else {
                lines.push(format!("column {name}.{}", canonical_sqlite(&p)));
            }
        }
    }
    for pragma in ["user_version", "application_id"] {
        let value = db.rows(&format!("select {pragma} as v from pragma_{pragma}")).await?.first().map(|r| r.text("v").to_string()).unwrap_or_default();
        if !value.is_empty() && value != "0" {
            lines.push(format!("pragma {pragma} {value}"));
        }
    }
    Ok(lines)
}

// ---------------------------------------------------------------------------------------------
// SQL Server. The lines are the diff engine's objects, each its id and its definition: the reader
// already writes every definition from the catalog views, with the names SQL Server chose for
// constraints left out, so two databases made from one file read the same.

#[cfg(not(feature = "cli"))]
async fn sqlserver(_: &mut Db) -> Result<Vec<String>, Error> {
    // An app's connection is never SQL Server's, since sqlx has no driver for it.
    Err(Error::new("SQL Server's schema is read by the reylo command".into()))
}

#[cfg(feature = "cli")]
async fn sqlserver(db: &mut Db) -> Result<Vec<String>, Error> {
    let schema = crate::diff::sqlserver::read(db).await?;
    Ok(schema
        .objects
        .values()
        .map(|o| match o.def.as_str() {
            "" => o.id.clone(),
            def if def.contains('\n') => format!("{} {}", o.id, json(def)),
            def => format!("{} {def}", o.id),
        })
        .collect())
}

/// Postgres's SQL on one line: the whitespace between two tokens read as one space, and each token
/// (a string, a quoted name, a dollar-quoted body) kept as written, so that `'a  b'` and `'a b'`
/// still differ.
fn one_line(sql: &str) -> String {
    let mut out = String::new();
    let mut last = 0;
    for t in tokenize(sql, Dialect::Postgres) {
        if !out.is_empty() && sql[last..t.start].chars().any(char::is_whitespace) {
            out.push(' ');
        }
        out.push_str(&sql[t.start..t.end]);
        last = t.end;
    }
    out
}


/// A MySQL expression with the names it quotes in lowercase: they name columns, whose names are
/// alike in any case, and MySQL keeps the case each was written in.
fn fold_names(expression: &str) -> String {
    let mut out = String::with_capacity(expression.len());
    // Inside a name, inside a string (`'…'`, where a backtick is text), and after a backslash in one.
    let (mut name, mut string, mut escaped) = (false, false, false);
    for ch in expression.chars() {
        match ch {
            _ if escaped => escaped = false,
            '\\' if string => escaped = true,
            '\'' if !name => string = !string,
            '`' if !string => name = !name,
            _ => {}
        }
        if name {
            out.extend(ch.to_lowercase());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Each view of a MySQL database as a catalog line: its body as `SHOW CREATE VIEW` writes it, past
/// its name and its column list, with `strip` taking the database's own name out, and what
/// `information_schema.views` says of its check option and security.
fn mysql_views(reads: &mut Reads, tools: &[String], strip: &(dyn Fn(&str) -> String + Sync)) -> Result<Vec<String>, Error> {
    // A view's algorithm is in its own statement alone.
    static ALGORITHM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^CREATE ALGORITHM=(\w+)").expect("a valid pattern"));
    let mut lines = Vec::new();
    for r in reads.rows(format!("select table_name as n, view_definition as def, check_option as opt, security_type as sec from information_schema.views where table_schema = database() and {}", mysql_project("table_name", &tools)))? {
        let text = reads.rows(format!("show create view `{}`", r.text("n").replace('`', "``")))?.first().map(|v| v.text("Create View").to_string()).unwrap_or_default();
        let algorithm = ALGORITHM.captures(&text).map(|c| c[1].to_string()).unwrap_or_default();
        let body = view_body(&text).unwrap_or_else(|| r.text("def").to_string());
        lines.push(format!("view {} as {} check={} security={} algorithm={algorithm}", r.text("n"), strip(&body), r.text("opt"), r.text("sec")));
    }
    Ok(lines)
}

/// The body of a MySQL `CREATE VIEW` statement: what follows the `AS` after its name and its column
/// list, without the check option, which is read apart.
fn view_body(text: &str) -> Option<String> {
    let tokens = tokenize(text, Dialect::Mysql);
    let mut k = tokens.iter().position(|t| t.upper() == "VIEW")? + 2;
    if tokens.get(k).is_some_and(|t| t.text == "(") {
        k += tokens[k..].iter().position(|t| t.text == ")")? + 1;
    }
    if tokens.get(k)?.upper() != "AS" {
        return None;
    }
    let body = text[tokens[k].end..].trim();
    Some(["CASCADED", "LOCAL"].iter().fold(body, |b, c| b.strip_suffix(&format!(" WITH {c} CHECK OPTION")).unwrap_or(b)).to_string())
}

#[cfg(test)]
mod tests {

    #[test]
    fn folds_quoted_names_and_leaves_strings() {
        assert_eq!(fold_names("(`C` + 1)"), "(`c` + 1)");
        assert_ne!(fold_names("json_extract(`j`, _utf8mb4'$.\"`A`\"')"), fold_names("json_extract(`j`, _utf8mb4'$.\"`a`\"')"));
        assert_eq!(fold_names("concat('it\\'s `X`', `Y`)"), "concat('it\\'s `X`', `y`)");
    }
    use super::*;

    /// A Postgres catalog waits on the network twice whatever the schema holds, where a read at a
    /// time waits once for each of its dozens of reads: through a proxy that reads the protocol's
    /// messages and passes each answer on late, a round trip is a query the client sends while it
    /// waits on no answer, on the server
    /// `REYLO_TEST_PG` names, and skipped without it. The session's settings are as they were after
    /// it, and the lines are a direct connection's.
    #[cfg(feature = "cli")]
    #[tokio::test(flavor = "current_thread")]
    async fn a_postgres_catalog_takes_two_round_trips() {
        use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let Ok(url) = std::env::var("REYLO_TEST_PG") else { return };
        let name = format!("reylo_catalog_trips_{}", std::process::id());
        let mut admin = Db::Postgres(crate::db::open_postgres(&url).await.unwrap(), false);
        admin.exec(&format!("drop database if exists {name}")).await.unwrap();
        admin.exec(&format!("create database {name}")).await.unwrap();
        let (head, _) = url.split_once('?').map_or(url.as_str(), |(u, _)| u).rsplit_once('/').unwrap();
        let mut db = Db::Postgres(crate::db::open_postgres(&format!("{head}/{name}")).await.unwrap(), false);
        db.exec("create type mood as enum ('ok', 'meh'); create table t (id int primary key, m mood not null default 'ok', note text check (note <> '')); create index on t (note); create view v as select id from t; create sequence s").await.unwrap();
        let expected = catalog(&mut db).await.unwrap();
        db.close().await;
        // Each side's messages, a type byte and a length that counts itself, read off the bytes as
        // they pass: the client's first, its startup, has no type byte.
        fn messages(pending: &mut Vec<u8>, bytes: &[u8], typed: &mut bool) -> Vec<u8> {
            pending.extend_from_slice(bytes);
            let mut kinds = Vec::new();
            loop {
                let at = usize::from(*typed);
                let Some(length) = pending.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize) else { break };
                if pending.len() < at + length {
                    break;
                }
                if *typed {
                    kinds.push(pending[0]);
                }
                pending.drain(..at + length);
                *typed = true;
            }
            kinds
        }
        let authority = head.split_once("//").unwrap().1;
        let (credentials, upstream) = authority.rsplit_once('@').map(|(c, h)| (format!("{c}@"), h.to_string())).unwrap_or((String::new(), authority.to_string()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // How many answers the client waits on, and how many queries it sent while it waited on
        // none: the first is the server's at startup, its first ReadyForQuery.
        let (waiting, trips) = (Arc::new(AtomicIsize::new(1)), Arc::new(AtomicUsize::new(0)));
        let (w, t) = (waiting.clone(), trips.clone());
        tokio::spawn(async move {
            let (client, _) = listener.accept().await.unwrap();
            let server = tokio::net::TcpStream::connect(upstream).await.unwrap();
            let ((mut client_in, mut client_out), (mut server_in, mut server_out)) = (client.into_split(), server.into_split());
            // The server's answers are read as they come, so that it never waits on the proxy, and
            // each is passed on 20 ms later, as one from across the internet is: a client that
            // sends its reads at once has sent them all before the first comes back.
            let (late, mut due) = tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
            tokio::spawn(async move {
                let mut buf = vec![0; 1 << 16];
                while let Ok(n @ 1..) = server_in.read(&mut buf).await {
                    if late.send((tokio::time::Instant::now() + std::time::Duration::from_millis(20), buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            });
            let w2 = w.clone();
            tokio::spawn(async move {
                let (mut pending, mut typed) = (Vec::new(), true);
                while let Some((at, bytes)) = due.recv().await {
                    tokio::time::sleep_until(at).await;
                    for kind in messages(&mut pending, &bytes, &mut typed) {
                        if kind == b'Z' {
                            w2.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    if client_out.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            });
            let (mut buf, mut pending, mut typed) = (vec![0; 1 << 16], Vec::new(), false);
            while let Ok(n @ 1..) = client_in.read(&mut buf).await {
                for kind in messages(&mut pending, &buf[..n], &mut typed) {
                    if matches!(kind, b'Q' | b'S') && w.fetch_add(1, Ordering::SeqCst) <= 0 {
                        t.fetch_add(1, Ordering::SeqCst);
                    }
                }
                if server_out.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });
        let mut db = Db::Postgres(crate::db::open_postgres(&format!("postgres://{credentials}127.0.0.1:{port}/{name}?sslmode=disable")).await.unwrap(), false);
        db.exec("set datestyle = 'SQL, DMY'; set search_path = pg_catalog").await.unwrap();
        let before = trips.load(Ordering::SeqCst);
        let lines = catalog(&mut db).await.unwrap();
        let taken = trips.load(Ordering::SeqCst) - before;
        let settings = db.rows("select current_setting('DateStyle') as d, current_setting('search_path') as p").await.unwrap();
        db.close().await;
        admin.exec(&format!("drop database {name} with (force)")).await.unwrap();
        admin.close().await;
        assert_eq!(lines, expected);
        assert_eq!(taken, 2, "the catalog's reads took {taken} round trips");
        assert_eq!((settings[0].text("d"), settings[0].text("p")), ("SQL, DMY", "pg_catalog"));
    }

    /// A MySQL catalog waits on the network three times whatever the schema holds: once for the
    /// session's settings and the tables left out, once for its reads, and once for each table's and
    /// view's own statement, which wait on the list of them; with a table left out (a gh-ost
    /// changelog), read by an account that may not read the privilege tables. Through a proxy that
    /// counts the client's queries, each a round trip, on the server `REYLO_TEST_MYSQL` names, and
    /// skipped without it. The session's quoting is as it was after it, and the lines are a direct
    /// connection's.
    #[cfg(feature = "cli")]
    #[tokio::test(flavor = "current_thread")]
    async fn a_mysql_catalog_takes_three_round_trips() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let Ok(url) = std::env::var("REYLO_TEST_MYSQL") else { return };
        let url = url.split_once('?').map_or(url.as_str(), |(u, _)| u).trim_end_matches('/').to_string();
        let server = url.split_once("//").unwrap().1.split('/').next().unwrap().to_string();
        let upstream = server.rsplit_once('@').map_or(server.clone(), |(_, h)| h.to_string());
        let name = format!("reylo_catalog_trips_{}", std::process::id());
        let base = if url.matches('/').count() > 2 { url.rsplit_once('/').unwrap().0.to_string() } else { url.clone() };
        let mut admin = Db::Mysql(crate::db::open_mysql(&format!("{base}/mysql")).await.unwrap());
        admin.exec(&format!("drop database if exists {name}")).await.unwrap();
        admin.exec(&format!("create database {name}")).await.unwrap();
        let mut db = Db::Mysql(crate::db::open_mysql(&format!("{base}/{name}")).await.unwrap());
        db.exec("create table t (id int primary key, note varchar(20) check (note <> ''), key (note)) comment 'kept'; create table u (id int primary key, t_id int references t (id)); create view v as select id from t; create table _t_ghc (id int primary key) comment 'gh-ost changelog'").await.unwrap();
        db.close().await;
        // An account of the schema alone, which the privilege tables refuse.
        let user = format!("reylo_trips_{}", std::process::id());
        admin.exec(&format!("drop user if exists '{user}'@'%'")).await.unwrap();
        admin.exec(&format!("create user '{user}'@'%' identified by 'trips'")).await.unwrap();
        admin.exec(&format!("grant all on {name}.* to '{user}'@'%'")).await.unwrap();
        let mut db = Db::Mysql(crate::db::open_mysql(&format!("mysql://{user}:trips@{upstream}/{name}")).await.unwrap());
        let expected = catalog(&mut db).await.unwrap();
        db.close().await;
        // The proxy: every byte passes as it is, and each command packet the client starts (a
        // 3-byte length, sequence 0, then the command's byte: 3, a query) counts.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let queries = Arc::new(AtomicUsize::new(0));
        let q = queries.clone();
        tokio::spawn(async move {
            let (client, _) = listener.accept().await.unwrap();
            let server = tokio::net::TcpStream::connect(upstream).await.unwrap();
            let ((mut client_in, mut client_out), (mut server_in, mut server_out)) = (client.into_split(), server.into_split());
            tokio::spawn(async move {
                let mut buf = vec![0; 1 << 16];
                while let Ok(n @ 1..) = server_in.read(&mut buf).await {
                    if client_out.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
            let (mut buf, mut pending) = (vec![0; 1 << 16], Vec::<u8>::new());
            while let Ok(n @ 1..) = client_in.read(&mut buf).await {
                pending.extend_from_slice(&buf[..n]);
                while pending.len() >= 4 {
                    let length = usize::from(pending[0]) | usize::from(pending[1]) << 8 | usize::from(pending[2]) << 16;
                    if pending.len() < 4 + length {
                        break;
                    }
                    if pending[3] == 0 && length > 0 && pending[4] == 3 {
                        q.fetch_add(1, Ordering::SeqCst);
                    }
                    pending.drain(..4 + length);
                }
                if server_out.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });
        let mut db = Db::Mysql(crate::db::open_mysql(&format!("mysql://{user}:trips@127.0.0.1:{port}/{name}")).await.unwrap());
        db.exec("set session sql_mode = 'ANSI_QUOTES,STRICT_TRANS_TABLES'").await.unwrap();
        db.exec("set session sql_quote_show_create = 0").await.unwrap();
        let before = queries.load(Ordering::SeqCst);
        let lines = catalog(&mut db).await.unwrap();
        let taken = queries.load(Ordering::SeqCst) - before;
        let settings = db.rows("select @@session.sql_mode as m, @@session.sql_quote_show_create as q").await.unwrap();
        db.close().await;
        admin.exec(&format!("drop database {name}")).await.unwrap();
        admin.exec(&format!("drop user '{user}'@'%'")).await.unwrap();
        admin.close().await;
        assert_eq!(lines, expected);
        assert!(lines.iter().any(|l| l == GRANTS_UNREAD) && !lines.iter().any(|l| l.contains("_t_ghc")), "{lines:?}");
        assert_eq!(taken, 3, "the catalog's reads took {taken} round trips");
        assert_eq!((settings[0].text("m"), settings[0].text("q")), ("ANSI_QUOTES,STRICT_TRANS_TABLES", "0"));
    }

    /// Statements sent together on MySQL answer each as it would alone: a statement that answers no
    /// rows, a setting, and one that fails, whose error is its own and after which the rest still
    /// run; on the server `REYLO_TEST_MYSQL` names, and skipped without it.
    #[cfg(feature = "cli")]
    #[tokio::test(flavor = "current_thread")]
    async fn statements_sent_together_on_mysql_answer_each_alone() {
        let Ok(url) = std::env::var("REYLO_TEST_MYSQL") else { return };
        let url = url.split_once('?').map_or(url.as_str(), |(u, _)| u).trim_end_matches('/').to_string();
        let base = if url.matches('/').count() > 2 { url.rsplit_once('/').unwrap().0.to_string() } else { url.clone() };
        let mut db = Db::Mysql(crate::db::open_mysql(&format!("{base}/mysql")).await.unwrap());
        let sqls: Vec<String> = ["select 1 as a", "set @reylo_together = 2", "select 1 as a from dual where false", "select no_such_column from dual", "select @reylo_together as b -- after a failure", "select 3 as c"].map(String::from).to_vec();
        let answers = db.rows_each(&sqls, usize::MAX).await.unwrap();
        db.close().await;
        let shown: Vec<Result<Vec<Option<String>>, bool>> = answers.into_iter().map(|a| a.map(|rows| rows.iter().map(|r| r.first().map(String::from)).collect()).map_err(|e| e.message.contains("no_such_column"))).collect();
        assert_eq!(shown, vec![Ok(vec![Some("1".into())]), Ok(vec![]), Ok(vec![]), Err(true), Ok(vec![Some("2".into())]), Ok(vec![Some("3".into())])]);
    }

    #[cfg(feature = "cli")]
    #[test]
    fn statements_go_together_within_the_servers_packet() {
        let sqls: Vec<String> = ["select 1", "select 22", "select 333"].map(String::from).to_vec();
        // Each takes its text and the three bytes of the separator's lines.
        assert_eq!(crate::db::together(&sqls, 11), 1);
        assert_eq!(crate::db::together(&sqls, 23), 2);
        assert_eq!(crate::db::together(&sqls, 1 << 20), 3);
        // One larger than the packet still goes, alone, as it did before statements went together.
        assert_eq!(crate::db::together(&sqls, 1), 1);
    }

    #[test]
    fn a_mysql_views_body_is_read_past_its_name_and_its_column_list() {
        assert_eq!(view_body("CREATE ALGORITHM=UNDEFINED DEFINER=`root`@`%` SQL SECURITY DEFINER VIEW `v` (`x AS y`) AS select 1 AS `x AS y` WITH CASCADED CHECK OPTION").as_deref(), Some("select 1 AS `x AS y`"));
        assert_eq!(view_body("CREATE VIEW `a AS b` AS select `t`.`id` AS `id` from (`t` join `u`)").as_deref(), Some("select `t`.`id` AS `id` from (`t` join `u`)"));
    }

    #[test]
    fn a_partitions_owner_line_goes_with_it() {
        let reference = vec!["table public.t partition by RANGE (id)".to_string()];
        let live = vec![reference[0].clone(), "table public.p partition of public.t FOR VALUES FROM (0) TO (10)".into(), "owner public.p lacks SELECT".into()];
        assert_eq!(without_extra_children(&live, &reference), reference);
        assert_eq!(without_children(&live), reference);
        // A child of several tables is one of its first's.
        let reference = vec!["table public.a".to_string(), "table public.b".into()];
        let live = [reference.clone(), vec!["table public.c inherits public.a, public.b".into(), "column public.c.x integer".into()]].concat();
        assert_eq!(without_extra_children(&live, &reference), reference);
    }

    #[test]
    fn a_views_text_keeps_the_spacing_inside_its_strings() {
        assert_eq!(one_line(" SELECT 'a  b' AS x,\n    \"y  z\"::text\n   FROM t;"), "SELECT 'a  b' AS x, \"y  z\"::text FROM t;");
        assert_ne!(one_line("SELECT 'a  b'"), one_line("SELECT 'a b'"));
        assert_ne!(one_line("SELECT $$a  b$$"), one_line("SELECT $$a b$$"));
    }

    #[test]
    fn a_postgres_rendering_reads_as_it_reads_back() {
        // `status in ('open', 'closed')` on a varchar column, as a database holds it and as one
        // made from that rendering does.
        let source = "constraint public.items items_status_check CHECK (((status)::text = ANY ((ARRAY['open'::character varying, 'closed'::character varying])::text[])))";
        let replayed = "constraint public.items items_status_check CHECK (((status)::text = ANY (ARRAY[('open'::character varying)::text, ('closed'::character varying)::text])))";
        assert_eq!(pg_reread(source), replayed);
        assert_eq!(pg_reread(replayed), replayed);
        // NOT IN, a partial index's predicate, a modifier, a qualified quoted type, an array within
        // the array, and an element already of the type.
        assert_eq!(
            pg_reread("CREATE INDEX i ON public.t USING btree (id) WHERE ((s)::text <> ALL ((ARRAY['a'::character varying, NULL::character varying])::text[]))"),
            "CREATE INDEX i ON public.t USING btree (id) WHERE ((s)::text <> ALL (ARRAY[('a'::character varying)::text, (NULL::character varying)::text]))"
        );
        assert_eq!(pg_reread("(ARRAY['a'::character varying, public.vf(), (x)::text])::text[]"), "ARRAY[('a'::character varying)::text, (public.vf())::text, (x)::text]");
        assert_eq!(pg_reread("(ARRAY['a'::character varying, (public.vf() COLLATE \"C\")])::text[]"), "ARRAY[('a'::character varying)::text, ((public.vf())::text COLLATE \"C\")]");
        assert_eq!(pg_reread("(ARRAY[1, '2.5'::numeric(4,1)])::numeric(10,2)[]"), "ARRAY[(1)::numeric(10,2), ('2.5'::numeric(4,1))::numeric(10,2)]");
        assert_eq!(pg_reread("(ARRAY['a'::text, true])::public.\"My Type\"[] = c"), "ARRAY[('a'::text)::public.\"My Type\", (true)::public.\"My Type\"] = c");
        assert_eq!(pg_reread("(ARRAY[ARRAY[1, 2], ARRAY[3, '4'::text]])::text[]"), "ARRAY[ARRAY[(1)::text, (2)::text], ARRAY[(3)::text, '4'::text]]");
        // A left-nested AND or OR is one, to any depth; a right-nested one is read as it is.
        assert_eq!(pg_reread("CHECK ((((a > 0) AND (b > 0)) AND (c > 0)))"), "CHECK (((a > 0) AND (b > 0) AND (c > 0)))");
        assert_eq!(pg_reread("((((a) OR (b)) OR (c)) OR d)"), "((a) OR (b) OR (c) OR d)");
        assert_eq!(pg_reread("((a > 0) AND ((b > 0) AND (c > 0)))"), "((a > 0) AND ((b > 0) AND (c > 0)))");
        // A row comparison of three or more columns, as the server stores it.
        for (source, replayed) in [
            ("CHECK ((((a IS DISTINCT FROM d) OR (b IS DISTINCT FROM e)) OR (c IS DISTINCT FROM f)))", "CHECK (((a IS DISTINCT FROM d) OR (b IS DISTINCT FROM e) OR (c IS DISTINCT FROM f)))"),
            ("CHECK ((NOT (((a IS DISTINCT FROM d) OR (b IS DISTINCT FROM e)) OR (c IS DISTINCT FROM f))))", "CHECK ((NOT ((a IS DISTINCT FROM d) OR (b IS DISTINCT FROM e) OR (c IS DISTINCT FROM f))))"),
            ("CHECK (((((a IS DISTINCT FROM d) OR (b IS DISTINCT FROM e)) OR (c IS DISTINCT FROM f)) AND (a > 0) AND (b > 0)))", "CHECK ((((a IS DISTINCT FROM d) OR (b IS DISTINCT FROM e) OR (c IS DISTINCT FROM f)) AND (a > 0) AND (b > 0)))"),
            ("CHECK ((((a <> d) OR (b <> e) OR (c <> f)) OR (a IS NULL)))", "CHECK (((a <> d) OR (b <> e) OR (c <> f) OR (a IS NULL)))"),
            (
                "CREATE TRIGGER t_changed AFTER UPDATE OF a, b, c ON public.t FOR EACH ROW WHEN ((((old.a IS DISTINCT FROM new.a) OR (old.b IS DISTINCT FROM new.b)) OR (old.c IS DISTINCT FROM new.c))) EXECUTE FUNCTION f()",
                "CREATE TRIGGER t_changed AFTER UPDATE OF a, b, c ON public.t FOR EACH ROW WHEN (((old.a IS DISTINCT FROM new.a) OR (old.b IS DISTINCT FROM new.b) OR (old.c IS DISTINCT FROM new.c))) EXECUTE FUNCTION f()",
            ),
            (
                "CREATE INDEX t_pi ON public.t USING btree (id) WHERE (((a IS DISTINCT FROM d) OR (b IS DISTINCT FROM e)) OR (c IS DISTINCT FROM f))",
                "CREATE INDEX t_pi ON public.t USING btree (id) WHERE ((a IS DISTINCT FROM d) OR (b IS DISTINCT FROM e) OR (c IS DISTINCT FROM f))",
            ),
        ] {
            assert_eq!(pg_reread(source), replayed);
            assert_eq!(pg_reread(replayed), replayed);
        }
        // Other operators, and what only looks alike, are left.
        for same in [
            "(((a) OR (b)) AND (c))",
            "((a = ANY (ARRAY[1, 2])) AND (b))",
            "(ARRAY['a'::text])",
            "('(ARRAY[a])::text[]'::text = b)",
            "((a) = (b))",
            // A column or a call may be an array itself, which the parser casts to an array.
            "COALESCE(NULL::text[], (ARRAY[arr])::text[])",
            "(ARRAY[f(x), arr])::text[]",
            // A collation where the type may take none, which the parser then drops.
            "(ARRAY['1'::character varying, (vf() COLLATE \"C\")])::integer[]",
            "(ARRAY['{a}'::character varying[]])::text[]",
            "(f(x) OVER (ORDER BY y ROWS BETWEEN 1 PRECEDING AND CURRENT ROW))",
        ] {
            assert_eq!(pg_reread(same), same);
        }
    }

    #[test]
    fn sqlite_text_reads_the_same_as_sqlite_and_turso_s_engine_store_it() {
        // Each schema row as SQLite stores it, and as Turso's engine stores the same statement.
        let pairs = [
            ("CREATE INDEX t_a on t (a)", "CREATE INDEX IF NOT EXISTS t_a ON t (a)"),
            ("CREATE UNIQUE INDEX t_b on t (b) where a <> 0 and b == 1", "CREATE UNIQUE INDEX IF NOT EXISTS t_b ON t (b) WHERE a != 0 AND b = 1"),
            ("CREATE TRIGGER tr after insert on t when new.a <> 0 begin update t set b = 1 where a == new.a; end", "CREATE TRIGGER IF NOT EXISTS tr AFTER INSERT ON t WHEN new.a != 0 BEGIN UPDATE t SET b = 1 WHERE a = new.a; END"),
            ("CREATE VIEW v as select a from t where a <> 1 and b == 2 and c is distinct from 'y' and c is not distinct from 'z'", "CREATE VIEW v AS SELECT a FROM t WHERE a != 1 AND b = 2 AND c IS NOT 'y' AND c IS 'z'"),
            ("CREATE TABLE t (a int, c text check (c <> 'x'))", "CREATE TABLE t (a int, c text CHECK (c <> 'x'))"),
        ];
        for (sqlite, turso) in pairs {
            assert_eq!(canonical_sqlite(&tokenize(sqlite, Dialect::Sqlite)), canonical_sqlite(&tokenize(turso, Dialect::Sqlite)), "{sqlite}");
        }
        // A string keeps what it says.
        assert_ne!(canonical_sqlite(&tokenize("select 'a <> b'", Dialect::Sqlite)), canonical_sqlite(&tokenize("select 'a != b'", Dialect::Sqlite)));
    }

    #[test]
    fn sqlite_text_is_canonical_whatever_its_spelling() {
        let a = canonical_sqlite(&tokenize("CREATE INDEX \"I\" ON t ( a , b )", Dialect::Sqlite));
        let b = canonical_sqlite(&tokenize("create index i on T(a,b)", Dialect::Sqlite));
        assert_eq!(a, b);
        assert_eq!(a, "create index i on t (a, b)");
    }
}
