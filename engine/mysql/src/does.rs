//! What a MySQL statement does beside the rows it reads and writes, read off the grammar's own tree
//! of it ([`syntax::mysql::parse_tree_with`]), which every statement has, a command and a view's
//! definition among them: the functions it calls, whether it locks the rows it reads, what it sets,
//! and what a command does ([`Does`], [`command`]).
//!
//! A call is the server's own only where the engine lists the built-in it names ([`listed`]): one
//! the grammar reads by a name (`concat(…)`, `app.f(…)`) written without a schema and unquoted, as
//! MySQL resolves a built-in's name before any function of a user's, and one it reads under a name
//! of its own (`COUNT(…)`, `SUBSTRING(… FROM …)`, `NOW()`), since the grammar, TiDB's, names some
//! that MySQL holds no built-in of. A form only MySQL's syntax writes (`VALUES(col)`, `CAST(…)`) is
//! the server's. Every other call names code the engine does not read: a stored function's, a
//! loadable one's, or a built-in's the engine does not know.

use reylo_engine_core::errors::Does;
use reylo_engine_core::types::{Capabilities, StatementKind};
use syntax::mysql::{kind_name, parse_tree_with, Options};
use syntax::tree::{NodeId, Tree};

/// The built-ins that leave state on the session: a named lock, the last insert id.
const SESSION: &[&str] = &["get_lock", "release_lock", "release_all_locks", "last_insert_id"];

/// The built-ins that reach past the connection: a file on the server, a wait on replication.
const EXTERNAL: &[&str] = &["load_file", "master_pos_wait", "source_pos_wait", "wait_for_executed_gtid_set"];

/// MySQL 8.4's native functions (`sql/item_create.cc`, those of a release build) that the engine's
/// other lists leave out, since none gives one value per call, or the engine reads no type of
/// theirs: none runs code of a user's.
const OTHER_NATIVE: &[&str] = &[
    "benchmark", "can_access_column", "can_access_database", "can_access_event", "can_access_table", "can_access_trigger", "can_access_user", "can_access_view", "connection_id",
    "convert_cpu_id_mask", "extractvalue", "gtid_subset", "gtid_subtract", "is_free_lock", "is_used_lock", "isnull", "master_pos_wait",
    "ps_current_thread_id", "ps_thread_id", "sha", "sleep", "source_pos_wait", "st_aswkb", "st_aswkt", "st_geomcollfromtxt", "st_geometryfromtext", "st_geometryfromwkb",
    "st_linestringfromtext", "st_linestringfromwkb", "st_multipointfromtext", "st_multipointfromwkb", "st_multipolygonfromtext", "st_multipolygonfromwkb", "st_numinteriorring",
    "st_polygonfromtext", "st_polygonfromwkb", "statement_digest", "statement_digest_text", "updatexml", "st_geometrycollectionfromtext", "st_geometrycollectionfromwkb",
    "st_multilinestringfromtext", "st_multilinestringfromwkb", "validate_password_strength", "wait_for_executed_gtid_set",
];

/// MySQL 8.4's built-ins the grammar reads under names of their own that the engine's lists leave
/// out: the window functions, and `INTERVAL(n, n1, …)`.
const OWN_SYNTAX: &[&str] = &["row_number", "rank", "dense_rank", "percent_rank", "cume_dist", "ntile", "lag", "lead", "first_value", "last_value", "nth_value", "interval"];

/// Whether a call of `name`, in lower case, written without a schema, unquoted and with its
/// parenthesis after it at once, is one of the server's built-ins the engine lists: those
/// [`crate::mysql_keys::BUILTINS`] vouches for, the aggregates, and the ones whose every call may
/// differ or that leave state on the session, those only the grammar names ([`OWN_SYNTAX`]), and the
/// rest of its native functions ([`OTHER_NATIVE`]). A built-in a version moved out of the server is
/// none there ([`crate::mysql::moved_out`]).
fn listed(name: &str) -> bool {
    let known = crate::mysql_keys::BUILTINS.contains(&name) || crate::mysql::AGGREGATES.contains(&name) || crate::mysql_keys::VARYING.contains(&name) || SESSION.contains(&name) || OWN_SYNTAX.contains(&name) || OTHER_NATIVE.contains(&name);
    known && !crate::mysql::moved_out(name)
}

/// What the tree of a statement says it does.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Read {
    /// Each call [`listed`] does not vouch for, as written.
    pub unlisted: Vec<String>,
    /// A locking clause, in the statement or a subquery.
    pub locks: bool,
    /// ON DUPLICATE KEY UPDATE.
    pub upserts: bool,
    /// A REPLACE, which deletes the row its key conflicts with.
    pub replaces: bool,
    /// A variable assigned (`@n := …`, `INTO @n`), or a built-in of [`SESSION`] called.
    pub session: bool,
    /// `INTO OUTFILE` or `INTO DUMPFILE`, a built-in of [`EXTERNAL`] called, or a global or
    /// persisted setting of the server's read.
    pub external: bool,
    /// A subquery, which reads tables a command's capabilities do not name.
    pub subquery: bool,
}

impl Read {
    /// What the statement, of `kind`, does, as the reads after its analysis take it.
    pub fn does(&self, kind: Option<StatementKind>) -> Does {
        Does {
            unlisted: self.unlisted.clone(),
            locks: self.locks,
            // An INSERT changes no key but through ON DUPLICATE KEY UPDATE or as a REPLACE.
            cascades: kind != Some(StatementKind::Insert) || self.upserts || self.replaces,
            session: self.session,
            external: self.external,
        }
    }
}

/// The tree of `sql` as a session of `opts` reads it, or `None` where the grammar refuses some of it.
fn tree(sql: &str, opts: Options) -> Option<Tree<'_>> {
    let tree = parse_tree_with(sql, opts);
    tree.errors.is_empty().then_some(tree)
}

/// What the statement `sql` does, as a session of `opts` reads it, or `None` where the grammar
/// refuses some of it.
pub(crate) fn read(sql: &str, opts: Options) -> Option<Read> {
    let tree = tree(sql, opts)?;
    Some(read_tree(&tree, tree.root, opts.ignore_space))
}

/// What the tree under `top` does, read by a session with IGNORE_SPACE where `ignore_space`.
fn read_tree(tree: &Tree, top: NodeId, ignore_space: bool) -> Read {
    let mut out = Read::default();
    // On a stack of its own: a statement may nest deeper than the thread's stack would take.
    let mut stack = vec![(top, None::<NodeId>)];
    while let Some((id, parent)) = stack.pop() {
        let node = tree.node(id);
        let kind = kind_name(node.kind);
        if node.leaf {
            match kind {
                // An assignment in an expression; SET's and an UPDATE's own `:=` stand under EqOrAssignmentEq.
                "\":=\"" if parent.is_none_or(|p| kind_name(tree.node(p).kind) != "EqOrAssignmentEq") => out.session = true,
                "\"identifier with double leading at\"" if global(tree.slice(id)) => out.external = true,
                _ => {}
            }
            continue;
        }
        match kind {
            "FunctionCallGeneric" | "FunctionCallKeyword" | "FunctionCallNonKeyword" | "SumExpr" | "WindowFuncCall" => match call(tree, id, ignore_space) {
                Ok(name) => {
                    out.session |= SESSION.contains(&name.as_str());
                    out.external |= EXTERNAL.contains(&name.as_str());
                }
                Err(written) => out.unlisted.push(written),
            },
            "SelectLock" => out.locks = true,
            "SelectIntoTarget" => {
                let file = tree.children(id).iter().any(|&c| matches!(kind_name(tree.node(c).kind), "\"OUTFILE\"" | "\"DUMPFILE\""));
                if file {
                    out.external = true;
                } else {
                    out.session = true;
                }
            }
            "OnDuplicateKeyUpdate" if node.end > node.start => out.upserts = true,
            "ReplaceIntoStmt" => out.replaces = true,
            "SubSelect" => out.subquery = true,
            _ => {}
        }
        for &child in tree.children(id).iter().rev() {
            stack.push((child, Some(id)));
        }
    }
    out.unlisted.sort();
    out.unlisted.dedup();
    out
}

/// A system variable that is the server's, not the session's: `@@global.x`, `@@persist.x`,
/// `@@persist_only.x`.
fn global(variable: &str) -> bool {
    let lower = variable.to_ascii_lowercase();
    ["@@global.", "@@persist.", "@@persist_only."].iter().any(|scope| lower.starts_with(scope))
}

/// A call as the engine takes it: its name in lower case where [`listed`] vouches for it, or else
/// the call as written up to its parenthesis. A call by name (`FunctionCallGeneric`) is a stored
/// function's where a schema stands before its name or the name is quoted, whatever built-in
/// shares it; and so is a call of a name MySQL reads as a built-in only with its parenthesis right
/// after it ([`crate::mysql::SPACE_SENSITIVE`]), where a blank or a comment stands between and the
/// session has no IGNORE_SPACE.
fn call(tree: &Tree, call: NodeId, ignore_space: bool) -> Result<String, String> {
    let kind = |id: NodeId| kind_name(tree.node(id).kind);
    let written = || tree.leaves_of(call).take_while(|&l| kind(l) != "'('").map(|l| tree.slice(l)).collect::<String>();
    let mut leaves = tree.leaves_of(call);
    let (Some(first), second) = (leaves.next(), leaves.next()) else { return Err(written()) };
    let text = tree.slice(first);
    let by_name = kind(call) == "FunctionCallGeneric";
    if by_name && (kind(first) != "\"identifier\"" || text.starts_with(['`', '"']) || second.is_some_and(|s| kind(s) == "'.'")) {
        return Err(written());
    }
    let name = text.to_ascii_lowercase();
    let spaced = second.is_some_and(|s| kind(s) == "'('" && tree.node(s).lead < tree.node(s).start);
    let vouched = listed(&name) && !(spaced && !ignore_space && crate::mysql::SPACE_SENSITIVE.contains(&name.as_str()));
    if vouched { Ok(name) } else { Err(written()) }
}

/// The tree of `sql`, as a session of `opts` reads it, with its one statement.
fn command_tree(sql: &str, opts: Options) -> Option<(Tree<'_>, NodeId)> {
    let tree = tree(sql, opts)?;
    let statement = statement(&tree)?;
    Some((tree, statement))
}

/// What a SET statement sets ([`set`]), or `None` where the engine does not read its form, or a
/// value runs what it does not read.
pub(crate) fn set_command(sql: &str, opts: Options) -> Option<Capabilities> {
    let (tree, statement) = command_tree(sql, opts)?;
    let mut capabilities = Capabilities::default();
    set(&tree, statement, opts.ignore_space, &mut capabilities).then_some(capabilities)
}

/// Whether an EXPLAIN (or a DESCRIBE) may run its statement: with ANALYZE, or where the engine
/// does not read it.
pub(crate) fn explain_runs(sql: &str, opts: Options) -> bool {
    match command_tree(sql, opts) {
        Some((tree, statement)) => kind_name(tree.node(statement).kind) != "ExplainStmt" || has_child(&tree, statement, "\"ANALYZE\""),
        None => true,
    }
}

/// Whether DDL makes or drops a temporary table, which is the session's: also where the engine
/// does not read it.
pub(crate) fn temporary(sql: &str, opts: Options) -> bool {
    match command_tree(sql, opts) {
        Some((tree, statement)) => tree.children(statement).iter().any(|&c| kind_name(tree.node(c).kind) == "OptTemporary" && tree.node(c).end > tree.node(c).start),
        None => true,
    }
}

/// The one statement of a tree, under its list.
fn statement(tree: &Tree) -> Option<NodeId> {
    let mut stack = vec![tree.root];
    while let Some(id) = stack.pop() {
        if kind_name(tree.node(id).kind) == "Statement" {
            return tree.children(id).first().copied();
        }
        stack.extend(tree.children(id).iter().rev());
    }
    None
}

fn has_child(tree: &Tree, id: NodeId, kind: &str) -> bool {
    tree.children(id).iter().any(|&c| kind_name(tree.node(c).kind) == kind)
}

/// What a SET statement sets, each target with every flag it implies: a user variable, a session
/// variable, the session's character set or the next transaction's characteristics are the
/// session's; a global or persisted variable, or the global transaction's characteristics, the
/// server's; autocommit commits the open transaction; a password or a default role is the
/// server's to keep in its own tables, as a GRANT is, and commits the open transaction too. A value
/// adds what it reads and calls. False where the engine does not read the form, or a value runs
/// what it does not read.
fn set(tree: &Tree, statement: NodeId, ignore_space: bool, capabilities: &mut Capabilities) -> bool {
    let read = read_tree(tree, statement, ignore_space);
    if !read.unlisted.is_empty() || read.subquery {
        return false;
    }
    capabilities.session |= read.session;
    capabilities.external |= read.external;
    let children = tree.children(statement);
    let kinds: Vec<&str> = children.iter().map(|&c| kind_name(tree.node(c).kind)).collect();
    match (kind_name(tree.node(statement).kind), kinds.as_slice()) {
        ("SetStmt", ["\"SET\"", "VariableAssignmentList"]) => {
            // In the order written: a GLOBAL, PERSIST or SESSION before a target holds for the
            // targets after it that name none.
            let mut server = false;
            let mut stack = vec![children[1]];
            while let Some(id) = stack.pop() {
                match kind_name(tree.node(id).kind) {
                    "VariableAssignmentList" => stack.extend(tree.children(id).iter().rev()),
                    "VariableAssignment" => {
                        if !assignment(tree, id, &mut server, capabilities) {
                            return false;
                        }
                    }
                    _ => {}
                }
            }
            true
        }
        ("SetStmt", ["\"SET\"", "\"PASSWORD\"", ..]) | ("SetDefaultRoleStmt", _) => {
            capabilities.ddl = true;
            capabilities.transaction = true;
            capabilities.unknown_tables();
            true
        }
        ("SetStmt", ["\"SET\"", "\"GLOBAL\"", "\"TRANSACTION\"", ..]) => {
            capabilities.external = true;
            true
        }
        ("SetStmt", ["\"SET\"", "\"TRANSACTION\"", ..] | ["\"SET\"", "\"SESSION\"" | "\"LOCAL\"", "\"TRANSACTION\"", ..]) | ("SetStmt", ["\"SET\"", "\"RESOURCE\"", "\"GROUP\"", "ResourceGroupName"]) | ("SetRoleStmt", _) => {
            capabilities.session = true;
            true
        }
        _ => false,
    }
}

/// What one target of a SET sets ([`set`]), where the targets before it leave a bare system
/// variable the server's (`server`, which a GLOBAL, PERSIST or SESSION before this one moves): false
/// where the engine does not read its form. A variable `@@global.x` names is the server's, and
/// one `@@x` or `@@session.x` names the session's, whatever came before.
fn assignment(tree: &Tree, id: NodeId, server: &mut bool, capabilities: &mut Capabilities) -> bool {
    let children = tree.children(id);
    let Some(&first) = children.first() else { return false };
    // The variable's own name, for autocommit, without its `@@`, its scope or its quotes.
    let name = |id: NodeId| {
        let written = tree.slice(id).trim_start_matches("@@");
        written.rsplit('.').next().unwrap_or(written).trim_matches(['`', '"']).to_ascii_lowercase()
    };
    let variable = || children.iter().find(|&&c| kind_name(tree.node(c).kind) == "VariableName").map(|&c| name(c));
    let (servers, named) = match kind_name(tree.node(first).kind) {
        "\"GLOBAL\"" | "\"PERSIST\"" | "\"PERSIST_ONLY\"" => {
            *server = true;
            (true, variable())
        }
        "\"SESSION\"" | "\"LOCAL\"" => {
            *server = false;
            (false, variable())
        }
        "VariableName" => (*server, Some(name(first))),
        "\"identifier with double leading at\"" => (global(tree.slice(first)), Some(name(first))),
        "\"identifier with single leading at\"" | "\"NAMES\"" | "CharsetKw" => (false, None),
        _ => return false,
    };
    if servers {
        capabilities.external = true;
    } else {
        capabilities.session = true;
        // Turning the session's autocommit on commits its open transaction.
        capabilities.transaction |= named.as_deref() == Some("autocommit");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(sql: &str) -> Read {
        read(sql, Options::default()).unwrap()
    }

    fn set_of(sql: &str) -> Option<Capabilities> {
        set_command(sql, Options::default())
    }

    #[test]
    fn a_call_is_the_servers_own_only_where_the_engine_lists_the_built_in() {
        // A name that starts with a digit is one name, a stored function's.
        assert_eq!(of("select 2fa_verify(?) as ok").unlisted, ["2fa_verify"]);
        // A loadable function is in no catalog the engine reads, and a name with a schema or in
        // backticks is a stored function's whatever built-in shares it.
        assert_eq!(of("select service_get_write_locks('ns', 'k', 0)").unlisted, ["service_get_write_locks"]);
        assert_eq!(of("select app.tax(price), `count`(x), `abs`(1) from t").unlisted, ["`abs`", "`count`", "app.tax"]);
        // Without IGNORE_SPACE a blank before the parenthesis makes `count` a stored function's.
        assert_eq!(of("select count (x) from t").unlisted, ["count"]);
        assert_eq!(read("select count (x) from t", Options { ignore_space: true, ..Options::default() }).unwrap().unlisted, Vec::<String>::new());
        // Built-ins, by the grammar's names and by the engine's list; a table, a WITH query or a
        // keyword before a parenthesis is no call.
        let plain = of("insert into total (n) with c (a) as (select 1) select coalesce(sum(a), 0) + abs (1) from c where a in (1, 2) and exists (select now(), substring(x from 1 for 3), values(n), json_extract(j, '$.a'), rank() over () from t)");
        assert_eq!(plain, Read { subquery: true, ..Read::default() });
        // A schema's function that `sys` holds is a stored function.
        assert_eq!(of("select sys.format_bytes(1)").unlisted, ["sys.format_bytes"]);
        // A name the grammar reads itself is checked too: MySQL has no TIDB_CURRENT_TSO, and without
        // IGNORE_SPACE a spaced JSON_ARRAYAGG is a stored function's.
        assert_eq!(of("select tidb_current_tso(), json_arrayagg (id), st_collect (g) from t").unlisted, ["json_arrayagg", "st_collect", "tidb_current_tso"]);
        assert_eq!(read("select json_arrayagg (id), st_collect (g) from t", Options { ignore_space: true, ..Options::default() }).unwrap().unlisted, Vec::<String>::new());
        assert_eq!(of("select interval(3, 1, 5), row_number() over (), ntile(2) over (), current_user, utc_date(), timestampadd(day, 1, d) from t").unlisted, Vec::<String>::new());
    }

    #[test]
    fn locks_into_and_assignments_are_read_off_the_tree() {
        assert!(!of("select substring(name from 1 for 3) from users where state = 'lock' and note = 'a:=b'").locks);
        assert!(!of("select j.* from json_table(?, '$[*]' columns (n for ordinality, a int path '$')) j").locks);
        assert!(of("select a from t where exists (select 1 from u for share)").locks);
        assert!(of("select x from t lock in share mode").locks);
        assert_eq!(of("select a into @a from t").session, true);
        assert_eq!(of("select @a := 1").session, true);
        assert_eq!(of("update t set a := 1").session, false);
        assert_eq!(of("select a from t into outfile '/tmp/a'"), Read { external: true, ..Read::default() });
        assert_eq!(of("select get_lock('a', 1), load_file('/etc/hosts')"), Read { session: true, external: true, ..Read::default() });
        assert_eq!(of("select isnull(a), sha(a), connection_id(), sleep(0), st_geometrycollectionfromtext(w) from t"), Read::default());
        assert_eq!(of("select source_pos_wait('log', 4)"), Read { external: true, ..Read::default() });
        assert_eq!(of("select @@global.time_zone, @@session.sql_mode").external, true);
        assert_eq!(of("select @@sql_mode").external, false);
    }

    #[test]
    fn an_insert_cascades_only_through_an_update_or_a_replace() {
        let insert = Some(StatementKind::Insert);
        assert!(!of("insert into posts (slug) values (replace(?, ' ', '-'))").does(insert).cascades);
        assert!(!of("insert into logs (action) values (\"update\")").does(insert).cascades);
        assert!(of("insert into posts (slug) values (?) on duplicate key update slug = values(slug)").does(insert).cascades);
        assert!(of("replace into posts (slug) values (?)").does(insert).cascades);
        assert!(of("delete from posts").does(Some(StatementKind::Delete)).cascades);
    }

    #[test]
    fn each_target_of_a_set_sets_every_flag_it_implies() {
        let flags = |c: Option<Capabilities>| c.map(|c| (c.session, c.external, c.transaction, c.ddl, c.tables_unknown()));
        assert_eq!(flags(set_of("SET @tz = @@global.time_zone")), Some((true, true, false, false, false)));
        assert_eq!(flags(set_of("SET @password = ?")), Some((true, false, false, false, false)));
        assert_eq!(flags(set_of("SET @x = now(), @y = @@session.sql_mode")), Some((true, false, false, false, false)));
        assert_eq!(flags(set_of("SET autocommit = 1, @a := 2")), Some((true, false, true, false, false)));
        for autocommit in ["SET @@session.autocommit = 0", "SET @@autocommit = 1", "SET @@`autocommit` = 1", "SET SESSION `autocommit` = 1"] {
            assert_eq!(flags(set_of(autocommit)), Some((true, false, true, false, false)), "{autocommit}");
        }
        assert_eq!(flags(set_command("SET \"autocommit\" = 1", Options { ansi_quotes: true, ..Options::default() })), Some((true, false, true, false, false)));
        assert_eq!(flags(set_of("SET @autocommit_was = @@autocommit")), Some((true, false, false, false, false)));
        // A GLOBAL holds for the bare targets after it; a variable's own `@@global.` for itself.
        assert_eq!(flags(set_of("SET GLOBAL max_connections = 10, sql_mode = ''")), Some((false, true, false, false, false)));
        assert_eq!(flags(set_of("SET @@GLOBAL.max_connections = 10, sql_mode = ''")), Some((true, true, false, false, false)));
        assert_eq!(flags(set_of("SET GLOBAL sql_mode = '', SESSION autocommit = 1")), Some((true, true, true, false, false)));
        assert_eq!(flags(set_of("SET GLOBAL autocommit = 1")), Some((false, true, false, false, false)));
        assert_eq!(flags(set_of("SET PERSIST x = 1")), Some((false, true, false, false, false)));
        assert_eq!(flags(set_of("SET NAMES utf8mb4")), Some((true, false, false, false, false)));
        assert_eq!(flags(set_of("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")), Some((true, false, false, false, false)));
        assert_eq!(flags(set_of("SET GLOBAL TRANSACTION ISOLATION LEVEL SERIALIZABLE")), Some((false, true, false, false, false)));
        assert_eq!(flags(set_of("SET PASSWORD = 'x'")), Some((false, false, true, true, true)));
        assert_eq!(flags(set_of("SET DEFAULT ROLE ALL TO u")), Some((false, false, true, true, true)));
        assert_eq!(flags(set_of("SET ROLE ALL")), Some((true, false, false, false, false)));
        // A subquery, or a call of code the engine does not read, runs what it does not read.
        for unread in ["SET @a = (select max(id) from t)", "SET @a = app.f()", "SET RESOURCE GROUP rg FOR 1"] {
            assert_eq!(set_of(unread), None, "{unread}");
        }
    }

    #[test]
    fn a_plan_runs_nothing_without_analyze_and_a_temporary_table_is_the_sessions() {
        let opts = Options::default();
        assert!(!explain_runs("explain select 1", opts));
        assert!(!explain_runs("describe t", opts));
        assert!(explain_runs("explain analyze select 1", opts));
        assert!(temporary("create temporary table t (a int)", opts));
        assert!(temporary("drop temporary table t", opts));
        assert!(!temporary("create table t (a int)", opts));
    }

}
