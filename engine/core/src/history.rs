//! The tables migration tools keep beside an application's own: Reylo Migrate's and other tools'.
//! Every reader of a database's schema leaves them out, the migrations' catalog, diff, dump and wipe
//! as much as the schema generators read, so that this one list is what each of them reads.

/// Reylo Migrate's history: a row per migration a database ran.
pub const HISTORY_TABLE: &str = "__reylo_migrations";

/// Where a run of Reylo Migrate marks a database that holds no lock a session can take (Aurora DSQL)
/// as in use: one row while the run lasts, made beside [`HISTORY_TABLE`] the first time a run needs it.
pub const RUN_TABLE: &str = "__reylo_migrations_lock";

/// The history tables other migration tools keep, each left out as Reylo's own is. A project that
/// moves to Reylo Migrate starts from its own schema, and a database that still holds its old tool's
/// table, which that tool may go on reading until the move is done, matches the files. Each is known
/// by a name no table of an application's takes, in any case, since a tool may write it in capitals
/// (Liquibase's `DATABASECHANGELOG`) and MySQL keeps a name's case where its files do; a generic one
/// (TypeORM's `migrations`) is not listed.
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

/// Every table a migration tool keeps: Reylo Migrate's own and other tools'.
pub fn tables() -> impl Iterator<Item = &'static str> {
    [HISTORY_TABLE, RUN_TABLE].into_iter().chain(OTHER_HISTORY_TABLES.iter().copied())
}

/// Whether `name` is a migration tool's table ([`tables`]), in any case.
pub fn is_history(name: &str) -> bool {
    tables().any(|t| t.eq_ignore_ascii_case(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reylo_tables_and_others_in_any_case() {
        assert!(is_history("__reylo_migrations"));
        assert!(is_history("__reylo_migrations_lock"));
        assert!(is_history("SEQUELIZEMETA"));
        assert!(is_history("__efmigrationshistory"));
        assert!(!is_history("migrations"));
        assert!(!is_history("users"));
    }
}
