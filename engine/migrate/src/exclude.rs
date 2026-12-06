//! What a project's `migrate.exclude` names (engine/core's [`Exclude`]): the objects every read of a
//! database leaves out, as it leaves out a migration tool's history. A command runs inside [`scope`]
//! with the project's lists, and every read takes them from there: each query is written with them,
//! so that a target and its shadows read alike.

use crate::Dialect;
use reylo_engine_core::config::Exclude;
use std::sync::Arc;

tokio::task_local! {
    static CURRENT: Arc<Exclude>;
}

/// Runs `f` with `exclude` as what every read leaves out.
pub async fn scope<F: std::future::Future>(exclude: Exclude, f: F) -> F::Output {
    CURRENT.scope(Arc::new(exclude), f).await
}

/// What the running command leaves out: none outside a [`scope`].
pub(crate) fn current() -> Arc<Exclude> {
    CURRENT.try_with(Arc::clone).unwrap_or_default()
}

/// A condition that holds where `name`, an expression, matches one of the patterns the project's
/// list `key` holds ([`like`]), written into the query: Aurora DSQL has no session setting to carry
/// them, and the one text serves every Postgres. Where the list is empty, it never holds.
pub(crate) fn pg_named(key: &str, name: &str) -> String {
    let current = current();
    let list = current.lists().into_iter().find(|(k, _)| *k == key).map(|(_, list)| list).unwrap_or_default();
    if list.is_empty() {
        return "false".into();
    }
    let patterns: Vec<String> = list.iter().map(|p| format!("E'{}'", like(p).replace('\\', "\\\\").replace('\'', "''"))).collect();
    format!("({name} like any (array[{}]))", patterns.join(", "))
}

/// A condition that holds where `grantee`, an expression for the oid of the role a privilege is granted
/// to, is PUBLIC or a role the project's `roles` list leaves alone: the privilege is Reylo's to read.
pub(crate) fn pg_grantee_kept(grantee: &str) -> String {
    format!("({grantee} = 0 or not {})", pg_named("roles", &format!("pg_get_userbyid({grantee})")))
}

/// The partitions that the project's lists have every read of a Postgres session leave out without a
/// partitioned table above them, at any depth, or the other way round, each as the relation left out
/// and the one kept, as the catalog tells them ([`crate::catalog::pg_left_out_relation`]). A wipe empties a
/// partitioned table and a reset drops it, with every partition, so the lists leave out both or
/// neither. What Reylo leaves out of itself is no choice of the project's, and is not refused here.
pub(crate) fn pg_partitions_left_out_alone() -> String {
    let (part, root) = (crate::catalog::pg_left_out_relation("c", "n"), crate::catalog::pg_left_out_relation("r", "rn"));
    let listed = |n: &str, c: &str| format!("({} or {})", pg_named("tables", &format!("({n}.nspname || '.' || {c}.relname)")), pg_named("schemas", &format!("{n}.nspname")));
    let name = |n: &str, c: &str| format!("format('%I.%I', {n}.nspname, {c}.relname)");
    let (part_name, root_name) = (name("n", "c"), name("rn", "r"));
    format!(
        "select case when {part} then {part_name} else {root_name} end as part, case when {part} then {root_name} else {part_name} end as root
        from pg_class c join pg_namespace n on n.oid = c.relnamespace cross join lateral pg_partition_ancestors(c.oid) a (relid) join pg_class r on r.oid = a.relid and r.oid <> c.oid join pg_namespace rn on rn.oid = r.relnamespace
        where c.relispartition and c.relkind in ('r', 'p', 'f') and ({part} and not {root} and {} or {root} and not {part} and {})
        order by 1, 2",
        listed("n", "c"),
        listed("rn", "r")
    )
}

/// Whether the project's lists may leave out a partition, so that a session is asked for one left out
/// alone ([`pg_partitions_left_out_alone`]).
pub(crate) fn may_leave_out_partitions(exclude: &Exclude) -> bool {
    !exclude.tables.is_empty() || !exclude.schemas.is_empty()
}

/// The refusal of one left out without the other ([`pg_partitions_left_out_alone`]), from its rows.
pub(crate) fn partition_refusal(rows: &[(String, String)]) -> Option<String> {
    let (out, kept) = rows.first()?;
    Some(format!("migrate.exclude leaves out {out} and not {kept}, but a partition goes with its partitioned table: leave out both or neither"))
}

/// `pattern`, a name with `*` for any run of characters and `?` for any one, as a LIKE pattern
/// escaped with `\`.
pub(crate) fn like(pattern: &str) -> String {
    let mut out = String::new();
    for ch in pattern.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            '*' => out.push('%'),
            '?' => out.push('_'),
            _ => out.push(ch),
        }
    }
    out
}

/// Whether `name` matches `pattern` ([`like`]'s rules), case-insensitively where `fold`.
pub(crate) fn matches(pattern: &str, name: &str, fold: bool) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = if fold { (pattern.to_lowercase().chars().collect(), name.to_lowercase().chars().collect()) } else { (pattern.chars().collect(), name.chars().collect()) };
    // Classic glob matching, `*` backtracking to the last star.
    let (mut i, mut j, mut star, mut mark) = (0, 0, None, 0);
    while j < n.len() {
        if i < p.len() && (p[i] == '?' || p[i] == n[j]) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == '*' {
            star = Some(i);
            mark = j;
            i += 1;
        } else if let Some(s) = star {
            i = s + 1;
            mark += 1;
            j = mark;
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

/// A condition that holds where `name`, an expression, matches one of `patterns`, written into the
/// query (MySQL's and SQLite's, whose LIKE matches in any case), with `!` as the escape, which no SQL
/// mode reads otherwise.
pub(crate) fn named(name: &str, patterns: &[String]) -> String {
    if patterns.is_empty() {
        return "false".into();
    }
    let escaped = |p: &str| {
        let mut out = String::new();
        for ch in p.chars() {
            match ch {
                '!' | '%' | '_' => {
                    out.push('!');
                    out.push(ch);
                }
                '*' => out.push('%'),
                '?' => out.push('_'),
                // A backslash in a quoted string is an escape under MySQL's default mode and a
                // character under NO_BACKSLASH_ESCAPES, so it is matched as any one character.
                '\\' => out.push('_'),
                _ => out.push(ch),
            }
        }
        out
    };
    let alternatives: Vec<String> = patterns.iter().map(|p| format!("{name} like {} escape '!'", crate::db::literal(&escaped(p)))).collect();
    format!("({})", alternatives.join(" or "))
}

/// The keys each dialect has objects for, and a refusal of a list it has none of.
pub fn check(exclude: &Exclude, dialect: Dialect) -> Result<(), String> {
    let has: &[&str] = match dialect {
        Dialect::Postgres => &["schemas", "tables", "triggers", "functions", "procedures", "publications", "event_triggers", "roles"],
        Dialect::Mysql => &["tables", "triggers", "functions", "procedures", "events"],
        Dialect::Sqlite => &["tables"],
        // SQL Server's reader leaves nothing out by name yet, so every list is refused there.
        Dialect::Sqlserver => &[],
    };
    for (key, list) in exclude.lists() {
        if dialect == Dialect::Sqlserver && !list.is_empty() {
            return Err(format!("migrate.exclude.{key} isn't read on SQL Server, which is in preview: list nothing under migrate.exclude for a SQL Server database"));
        }
        if dialect == Dialect::Sqlite && key == "triggers" && !list.is_empty() {
            // A migration that changes a SQLite table's columns makes it again, and the old table's
            // triggers go with it: one left out would be gone after it, unmade.
            return Err("migrate.exclude.triggers isn't read on SQLite: a migration that rebuilds a table drops its triggers, so Reylo keeps every trigger in the migrations".into());
        }
        if !list.is_empty() && !has.contains(&key) {
            let name = match dialect {
                Dialect::Postgres => "Postgres",
                Dialect::Mysql => "MySQL",
                Dialect::Sqlite => "SQLite",
                Dialect::Sqlserver => "SQL Server",
            };
            return Err(format!("migrate.exclude.{key} names {}, which {name} has none of", key.replace('_', " ")));
        }
    }
    Ok(())
}

/// A digest of the lists, which a fingerprint and a cache key carry: a list changed reads the
/// database anew. Empty where nothing is left out, so that a project with none keeps its old ones.
pub(crate) fn digest(exclude: &Exclude) -> String {
    if exclude.is_empty() {
        return String::new();
    }
    let mut h = crate::cache::Sha256::new();
    for (key, list) in exclude.lists() {
        // Each list's length, so that a name moved from one list to the next changes it.
        h.part(key.as_bytes()).part(list.len().to_string().as_bytes());
        for name in list {
            h.part(name.as_bytes());
        }
    }
    crate::cache::hex(&h.finish()[..6])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_matches_as_a_glob() {
        assert!(matches("public.flow_*", "public.flow_watermarks", false));
        assert!(matches("_vt_???_*", "_vt_hld_abc", false));
        assert!(!matches("public.flow_*", "reporting.flow_watermarks", false));
        assert!(!matches("Orders", "orders", false));
        assert!(matches("Orders", "orders", true));
        assert!(matches("*", "", false));
        assert_eq!(like("a_b%c*d?\\"), "a\\_b\\%c%d_\\\\");
    }

    #[test]
    fn a_list_a_dialect_has_no_objects_for_is_refused() {
        let exclude = Exclude { schemas: vec!["x".into()], ..Exclude::default() };
        assert!(check(&exclude, Dialect::Postgres).is_ok());
        assert_eq!(check(&exclude, Dialect::Sqlite).unwrap_err(), "migrate.exclude.schemas names schemas, which SQLite has none of");
        assert!(check(&Exclude { events: vec!["e".into()], ..Exclude::default() }, Dialect::Postgres).is_err());
        assert!(check(&Exclude { triggers: vec!["t".into()], ..Exclude::default() }, Dialect::Sqlite).is_err());
        let roles = Exclude { roles: vec!["app_*".into()], ..Exclude::default() };
        assert!(check(&roles, Dialect::Postgres).is_ok());
        assert_eq!(check(&roles, Dialect::Mysql).unwrap_err(), "migrate.exclude.roles names roles, which MySQL has none of");
        assert!(check(&roles, Dialect::Sqlite).is_err());
    }

    #[tokio::test]
    async fn a_list_is_written_into_the_condition_it_names() {
        assert_eq!(pg_named("roles", "r"), "false");
        let exclude = Exclude { roles: vec!["app_*".into(), "o'k_x".into()], ..Exclude::default() };
        let condition = scope(exclude, async { pg_named("roles", "r") }).await;
        assert_eq!(condition, r"(r like any (array[E'app\\_%', E'o''k\\_x']))");
        assert_eq!(scope(Exclude { tables: vec!["t".into()], ..Exclude::default() }, async { pg_named("roles", "r") }).await, "false");
    }

    #[test]
    fn a_name_in_another_list_digests_otherwise() {
        let tables = Exclude { tables: vec!["triggers".into()], ..Exclude::default() };
        let triggers = Exclude { triggers: vec!["triggers".into()], ..Exclude::default() };
        assert_ne!(digest(&tables), digest(&triggers));
        assert_eq!(digest(&Exclude::default()), "");
    }
}
