//! Postgres's schema as the diff engine's objects. Every definition is the server's own rendering
//! (`pg_get_viewdef`, `pg_get_constraintdef`, `pg_get_functiondef`, `pg_get_triggerdef`, …), read
//! with an empty search_path so that every name is qualified, and every dependency is the server's
//! own record of it (`pg_depend`): nothing of the database is parsed. The objects are those the
//! comparator reads, with the same exclusions: the platform's roles' objects, extensions' members,
//! and the history tables, Reylo's own and other tools', and also the comments and privileges it does not read. What the plan
//! creates an object with is then the text `schema.sql` declared it with, where `declare` can match
//! the two, since the server's rendering of an expression is not always one it reads back to itself.

use super::{Alterer, Change, Kind, Object, Schema, TypeClass};
use crate::catalog::{not_extension, not_platform, not_platform_schema, pg_not_history, pg_not_history_schema, project_extension, project_relation};
use crate::db::{Db, Row};
use crate::{Dialect, Error};
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

mod declared;
pub(crate) use declared::{path_set, quote_ident};

/// Rewrites the create statements of `schema`, which `read` read from the database `db` is
/// connected to, from the text `sql` declared each object with: `sql` is the file that built that
/// database (`schema.sql`), and its unqualified names resolve through the search_path `db` has.
/// An object the file's text cannot be matched to keeps the server's rendering.
pub async fn declare(db: &mut Db, schema: &mut Schema, sql: &str) -> Result<(), Error> {
    let rows = db.rows("select format('%s', array_to_json(current_schemas(false))) as path").await?;
    let path: Vec<String> = rows.first().and_then(|r| serde_json::from_str(r.text("path")).ok()).unwrap_or_default();
    let found = declared::read(schema, sql, &path);
    declared::apply(schema, &found);
    // An index whose partitions' indexes are attached to it is made on its table alone, as the
    // server renders it, whatever the file wrote: each of those is made and attached on its own.
    for o in schema.objects.values_mut() {
        if let Some(rendering) = o.extra.iter().find_map(|l| l.strip_prefix("rendering ")).map(String::from) {
            if let Some(first) = o.create.first_mut() {
                schema.verbatim.remove(first.as_str());
                *first = rendering;
            }
        }
    }
    Ok(())
}

/// Writes `statements` as a person writes `schema.sql`: words in lowercase, and names in the first
/// schema of the search_path `db` has without their schema, as they resolve to it there. The
/// server's renderings are read under an empty search_path, so they qualify every name and
/// uppercase their keywords. Both changes keep a statement's meaning: an unquoted word's case means
/// nothing to Postgres (a name that needs its case is quoted), and a name keeps its schema where
/// pg_catalog, which every search_path reads first, has a relation, type or function of that name.
/// Strings, dollar-quoted bodies, quoted names and comments keep their text, and so do comment
/// lines and the statements in `verbatim`, which `schema.sql` wrote.
pub async fn style_statements(db: &mut Db, statements: &mut [String], verbatim: &BTreeSet<String>) -> Result<(), Error> {
    let first = first_schema(db).await?;
    let builtin = builtin_names(db).await?;
    for s in statements.iter_mut() {
        if !s.starts_with("--") && !verbatim.contains(s.as_str()) {
            *s = styled(s, &first, &builtin);
        }
    }
    Ok(())
}

/// A plan written as `style_statements` writes statements, its comments naming what it loses or
/// renames without the schema its statements leave out.
pub async fn style(db: &mut Db, plan: &mut super::Plan, verbatim: &BTreeSet<String>) -> Result<(), Error> {
    style_statements(db, &mut plan.statements, verbatim).await?;
    let first = first_schema(db).await?;
    if first.is_empty() {
        return Ok(());
    }
    let qualified = format!(" {first}.");
    for loss in plan.losses.iter_mut().chain(plan.renames.iter_mut().map(|(old, _, _)| old)).chain(plan.narrowings.iter_mut().map(|(id, _)| id)).chain(plan.pairs.iter_mut().map(|(old, _, _, _)| old)) {
        *loss = loss.replacen(&qualified, " ", 1);
    }
    // A comment holding SQL (what to write instead of a guessed rename) is written as SQL is.
    let builtin = builtin_names(db).await?;
    for s in plan.statements.iter_mut().filter(|s| s.starts_with("--")) {
        *s = match s.strip_prefix("--   ") {
            Some(sql) => format!("--   {}", styled(sql, &first, &builtin)),
            None => s.replace(&qualified, " "),
        };
    }
    Ok(())
}

/// The names of pg_catalog's relations, types and functions, which an unqualified name could mean.
async fn builtin_names(db: &mut Db) -> Result<BTreeSet<String>, Error> {
    Ok(db
        .rows(
            "select relname::text as n from pg_class where relnamespace = 'pg_catalog'::regnamespace
             union select typname::text from pg_type where typnamespace = 'pg_catalog'::regnamespace
             union select proname::text from pg_proc where pronamespace = 'pg_catalog'::regnamespace",
        )
        .await?
        .iter()
        .map(|r| r.text("n").to_string())
        .collect())
}

pub async fn first_schema(db: &mut Db) -> Result<String, Error> {
    Ok(db.rows("select coalesce(current_schema(), '') as s").await?.first().map(|r| r.text("s").to_string()).unwrap_or_default())
}

fn styled(sql: &str, first: &str, builtin: &BTreeSet<String>) -> String {
    use crate::sql::TokenKind::{Quoted, Symbol, Word};
    let tokens = crate::sql::tokenize(sql, Dialect::Postgres);
    // A name as the catalog holds it: a word folded to lowercase, a quoted name unquoted.
    let name = |t: &crate::sql::Token| match t.kind {
        Word => Some(t.text.to_ascii_lowercase()),
        Quoted => Some(t.text.get(1..t.text.len().saturating_sub(1)).unwrap_or_default().replace("\"\"", "\"")),
        _ => None,
    };
    let dot = |k: usize| tokens.get(k).is_some_and(|t| t.kind == Symbol && t.text == ".");
    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    let mut k = 0;
    while k < tokens.len() {
        let t = &tokens[k];
        out.push_str(&sql[at..t.start]);
        at = t.end;
        let qualifies = !first.is_empty()
            && name(t).as_deref() == Some(first)
            && dot(k + 1)
            && !(k > 0 && dot(k - 1))
            && tokens.get(k + 2).and_then(name).is_some_and(|n| !builtin.contains(&n));
        if qualifies {
            // The schema and its dot go; the name they qualify follows as it is.
            at = tokens[k + 1].end;
            k += 2;
            continue;
        }
        out.push_str(&if t.kind == Word { t.text.to_ascii_lowercase() } else { t.text.clone() });
        k += 1;
    }
    out.push_str(&sql[at..]);
    out
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Where a dependency record points, as the reader maps it to an object.
#[derive(Default)]
struct Ids {
    /// pg_class oids: tables, views, sequences, indexes, composite types.
    class: BTreeMap<u32, String>,
    /// (table oid, attnum): columns; a view's columns map to the view.
    column: BTreeMap<(u32, i32), String>,
    types: BTreeMap<u32, String>,
    procs: BTreeMap<u32, String>,
    namespaces: BTreeMap<u32, String>,
    extensions: BTreeMap<u32, String>,
    constraints: BTreeMap<u32, String>,
    rewrites: BTreeMap<u32, String>,
    attrdefs: BTreeMap<u32, String>,
    triggers: BTreeMap<u32, String>,
    policies: BTreeMap<u32, String>,
    statistics: BTreeMap<u32, String>,
    collations: BTreeMap<u32, String>,
    operators: BTreeMap<u32, String>,
    opclasses: BTreeMap<u32, String>,
    opfamilies: BTreeMap<u32, String>,
    casts: BTreeMap<u32, String>,
    servers: BTreeMap<u32, String>,
    publications: BTreeMap<u32, String>,
    event_triggers: BTreeMap<u32, String>,
    wrappers: BTreeMap<u32, String>,
    /// (catalog, oid) of an extension's member: the extension, which stands for it.
    members: BTreeMap<(String, u32), String>,
}

impl Ids {
    fn of(&self, class: &str, oid: u32, sub: i32) -> Option<String> {
        match class {
            "pg_class" if sub > 0 => self.column.get(&(oid, sub)).or_else(|| self.class.get(&oid)).cloned(),
            "pg_class" => self.class.get(&oid).cloned(),
            "pg_type" => self.types.get(&oid).cloned(),
            "pg_proc" => self.procs.get(&oid).cloned(),
            "pg_namespace" => self.namespaces.get(&oid).cloned(),
            "pg_extension" => self.extensions.get(&oid).cloned(),
            "pg_constraint" => self.constraints.get(&oid).cloned(),
            "pg_rewrite" => self.rewrites.get(&oid).cloned(),
            "pg_attrdef" => self.attrdefs.get(&oid).cloned(),
            "pg_trigger" => self.triggers.get(&oid).cloned(),
            "pg_policy" => self.policies.get(&oid).cloned(),
            "pg_statistic_ext" => self.statistics.get(&oid).cloned(),
            "pg_collation" => self.collations.get(&oid).cloned(),
            "pg_operator" => self.operators.get(&oid).cloned(),
            "pg_opclass" => self.opclasses.get(&oid).cloned(),
            "pg_opfamily" => self.opfamilies.get(&oid).cloned(),
            "pg_cast" => self.casts.get(&oid).cloned(),
            "pg_foreign_server" => self.servers.get(&oid).cloned(),
            "pg_publication" => self.publications.get(&oid).cloned(),
            "pg_event_trigger" => self.event_triggers.get(&oid).cloned(),
            "pg_foreign_data_wrapper" => self.wrappers.get(&oid).cloned(),
            _ => None,
        }
        .or_else(|| self.members.get(&(class.to_string(), oid)).cloned())
    }
}

/// Whether the object (`alias` of the catalog `table`) is one the server made with another and
/// drops with it, which no plan makes or drops itself: a range type's constructor functions, its
/// multirange's and the cast between them.
fn made_with(table: &str, alias: &str) -> String {
    format!("exists (select 1 from pg_depend dep where dep.classid = '{table}'::regclass and dep.objid = {alias}.oid and dep.deptype = 'i')")
}

fn oid(r: &Row, name: &str) -> u32 {
    r.text(name).parse().unwrap_or(0)
}

fn table_word(kind: &str) -> &'static str {
    match kind {
        "v" => "view",
        "m" => "materialized view",
        "f" => "foreign table",
        "S" => "sequence",
        "c" => "type",
        _ => "table",
    }
}

/// The schema of the database `db` is connected to.
pub async fn read(db: &mut Db) -> Result<Schema, Error> {
    read_in(db, None).await
}

/// The platform's schemas `schemas` of the database `db` is connected to, alone, and all they hold,
/// whoever owns it: what a shadow database is given of its target's platform, so that a migration
/// that uses it replays (`references auth.users`). Without what no shadow takes from the platform:
/// extensions, which a shadow makes itself; privileges, owners and comments; policies, which are
/// the project's; and a trigger whose function is outside `schemas`, which the project made on the
/// platform's table (`on_auth_user_created`, calling `public.handle_new_user()`) and its own SQL
/// makes again.
pub async fn read_platform(db: &mut Db, schemas: &[String]) -> Result<Schema, Error> {
    let mut schema = read_in(db, Some(schemas)).await?;
    schema.objects.retain(|_, o| !matches!(o.kind, Some(Kind::Grant | Kind::Comment | Kind::Policy)));
    Ok(schema)
}

/// What the platform's schemas `schemas` hold that [`read_platform`] makes nothing of, each as
/// `pg_identify_object` names it (`text search configuration auth.search`): the kinds no reading
/// of Reylo's defines, which a plan can't make.
pub async fn platform_unread(db: &mut Db, schemas: &[String]) -> Result<Vec<String>, Error> {
    let named = schemas.iter().map(|n| literal(n)).collect::<Vec<_>>().join(", ");
    let rows = db
        .rows(&format!(
            "select o.type || ' ' || o.identity as what from (
               select 'pg_ts_config'::regclass as classid, x.oid as objid, x.cfgnamespace as ns from pg_ts_config x
               union all select 'pg_ts_dict'::regclass, x.oid, x.dictnamespace from pg_ts_dict x
               union all select 'pg_ts_parser'::regclass, x.oid, x.prsnamespace from pg_ts_parser x
               union all select 'pg_ts_template'::regclass, x.oid, x.tmplnamespace from pg_ts_template x
               union all select 'pg_conversion'::regclass, x.oid, x.connamespace from pg_conversion x
             ) k join pg_namespace n on n.oid = k.ns, lateral pg_identify_object(k.classid, k.objid, 0) o
             where n.nspname = any(array[{named}]::name[])
               and not exists (select 1 from pg_depend e where e.classid = k.classid and e.objid = k.objid and e.deptype = 'e')
             order by 1"
        ))
        .await?;
    Ok(rows.iter().map(|r| r.text("what").to_string()).collect())
}

async fn read_in(db: &mut Db, platform: Option<&[String]>) -> Result<Schema, Error> {
    db.exec("set search_path = ''").await?;
    let result = read_objects(db, platform).await;
    db.exec("reset search_path").await?;
    // Every rendering as it reads back, as the catalog compares them: a database made from another's
    // rendering then reads as the same.
    result.map(|mut s| {
        // A comment's text is no SQL.
        for o in s.objects.values_mut().filter(|o| o.kind != Some(Kind::Comment)) {
            o.def = crate::catalog::pg_reread(&o.def);
            for text in o.create.iter_mut().chain(o.extra.iter_mut()) {
                *text = crate::catalog::pg_reread(text);
            }
        }
        s
    })
}

/// The objects of the project's, or with `platform`, those in the platform's schemas it names.
async fn read_objects(db: &mut Db, platform: Option<&[String]>) -> Result<Schema, Error> {
    let mut s = Schema::default();
    let mut ids = Ids::default();
    // Each cast of a user's, with its source type's oid.
    let mut cast_sources: Vec<(String, u32)> = Vec::new();
    // Reading the platform's schemas, what is in one of them is read whoever owns it, and nothing
    // in no schema (an extension, a cast, a publication, an event trigger, a foreign server) is.
    let named = platform.map(|list| format!("array[{}]::name[]", list.iter().map(|n| literal(n)).collect::<Vec<_>>().join(", ")));
    let ns = match &named {
        Some(list) => format!("{} and n.nspname = any({list})", crate::catalog::user_ns()),
        None => crate::catalog::user_ns(),
    };
    let ns = ns.as_str();
    let not_platform = |owner: &str| if platform.is_some() { "true".to_string() } else { not_platform(owner) };
    let not_platform_schema = |n: &str| if platform.is_some() { "true".to_string() } else { not_platform_schema(n) };
    let project_relation = |c: &str, n: &str| if platform.is_some() { "true".to_string() } else { project_relation(c, n) };
    let project_extension = |x: &str, n: &str| if platform.is_some() { "false".to_string() } else { project_extension(x, n) };
    let database_wide = |owner: &str| if platform.is_some() { "false".to_string() } else { not_platform(owner) };
    // The history tables, and what comes with them, are left out: `c` or `t` the `pg_class` row. A
    // table of the platform's is read whatever its name, a history table's (`auth.schema_migrations`).
    let kept = |condition: String| if platform.is_some() { "true".to_string() } else { condition };
    let (kept_c, kept_t, kept_rel) = (kept(pg_not_history("c")), kept(pg_not_history("t")), kept(pg_not_history("c")));
    let pg_not_history_schema = |n: &str| kept(pg_not_history_schema(n));
    // A trigger's function, `f`: in the platform's schemas, where they are read.
    let trigger_function = match &named {
        Some(list) => format!("(select fn.nspname from pg_namespace fn where fn.oid = f.pronamespace) = any({list})"),
        None => "true".to_string(),
    };

    for r in db
        .rows(&format!(
            "select n.oid, format('%I', n.nspname) as name, {} as acl from pg_namespace n where {ns} and {} and {} and {}",
            acl("n.nspacl", 'n', "n.nspowner"),
            not_extension("pg_namespace", "n"),
            not_platform_schema("n"),
            pg_not_history_schema("n")
        ))
        .await?
    {
        let id = format!("schema {}", r.text("name"));
        ids.namespaces.insert(oid(&r, "oid"), id.clone());
        let create = if r.text("name") == "public" { "create schema if not exists public".to_string() } else { format!("create schema {}", r.text("name")) };
        s.add(Object { id: id.clone(), kind: Some(Kind::Schema), def: String::new(), create: vec![create], drop: vec![format!("drop schema {}", r.text("name"))], ..Object::default() });
        grants(&mut s, r.text("acl"), r.text("name"), &id, "schema");
    }

    for r in db
        .rows(&format!(
            "select x.oid, format('%I', x.extname) as name, format('%I', n.nspname) as schema,
              nullif(obj_description(x.oid, 'pg_extension'), (select a.comment from pg_available_extensions a where a.name = x.extname)) as comment,
              (select a.comment from pg_available_extensions a where a.name = x.extname) as made_with
            from pg_extension x join pg_namespace n on n.oid = x.extnamespace where x.extname <> 'plpgsql' and {}",
            project_extension("x", "n")
        ))
        .await?
    {
        let id = format!("extension {}", r.text("name"));
        ids.extensions.insert(oid(&r, "oid"), id.clone());
        // A comment other than the one the extension is made with, which a drop puts back.
        if let Some(comment) = r.get("comment") {
            let on = format!("extension {}", r.text("name"));
            s.add(Object {
                id: format!("comment {id}"),
                kind: Some(Kind::Comment),
                owner: Some(id.clone()),
                def: comment.to_string(),
                create: vec![format!("comment on {on} is {}", literal(comment))],
                drop: vec![format!("comment on {on} is {}", r.get("made_with").map(literal).unwrap_or_else(|| "null".into()))],
                change: Change::Alter { blocks: false },
                ..Object::default()
            });
        }
        s.add(Object {
            id,
            kind: Some(Kind::Extension),
            def: r.text("schema").to_string(),
            create: vec![format!("create extension if not exists {} with schema {}", r.text("name"), r.text("schema"))],
            drop: vec![format!("drop extension {}", r.text("name"))],
            change: Change::Alter { blocks: false },
            ..Object::default()
        });
    }

    for r in db.rows("select format('%s', d.classid::regclass) as cls, d.objid, d.refobjid from pg_depend d where d.deptype = 'e' and d.refclassid = 'pg_extension'::regclass").await? {
        if let Some(ext) = ids.extensions.get(&oid(&r, "refobjid")).cloned() {
            ids.members.insert((r.text("cls").to_string(), oid(&r, "objid")), ext);
        }
    }

    // Privileges granted or revoked on what an extension made since it made it, which go with the
    // extension; plpgsql's language's, which no object of the schema stands for, on their own.
    for r in db.rows(&crate::catalog::extension_member_privileges()).await? {
        let ext = format!("extension {}", r.text("ext"));
        let owner = s.objects.contains_key(&ext).then_some(ext);
        let parts: Vec<serde_json::Value> = serde_json::from_str(r.text("privileges")).unwrap_or_default();
        let privileges = serde_json::json!([parts.first(), parts.get(1), null, null, "current_user"]).to_string();
        let before: BTreeSet<String> = s.objects.keys().cloned().collect();
        grants_of(&mut s, &privileges, r.text("identity"), owner.as_deref(), crate::catalog::privilege_target(r.text("type")));
        for o in s.objects.values_mut().filter(|o| !before.contains(&o.id)) {
            o.extra.push(super::ENVIRONMENTS.to_string());
        }
    }

    // A trusted language's comment (plpgsql's, sql's), which every database has from its making.
    for r in db.rows("select format('%I', l.lanname) as name, obj_description(l.oid, 'pg_language') as comment from pg_language l where l.lanpltrusted").await? {
        let Some(comment) = r.get("comment") else { continue };
        let on = format!("language {}", r.text("name"));
        s.add(Object {
            id: format!("comment {on}"),
            kind: Some(Kind::Comment),
            def: comment.to_string(),
            create: vec![format!("comment on {on} is {}", literal(comment))],
            drop: vec![format!("comment on {on} is null")],
            change: Change::Alter { blocks: false },
            ..Object::default()
        });
    }

    let version: i64 = db.rows("select current_setting('server_version_num') as v").await?.first().and_then(|r| r.first()?.parse().ok()).unwrap_or(0);
    // A collation's locale is `colllocale` from Postgres 17, `colliculocale` in 15 and 16, and an
    // ICU collation's `collcollate` before; its rules are Postgres 16's. Read through `to_jsonb`, a
    // column the server lacks is null rather than an error.
    for r in db
        .rows(&format!(
            "select co.oid, format('%I.%I', n.nspname, co.collname) as name, co.collprovider as provider, co.collisdeterministic as det,
              co.collcollate as lc_collate, co.collctype as lc_ctype,
              coalesce(to_jsonb(co) ->> 'colllocale', to_jsonb(co) ->> 'colliculocale', co.collcollate) as locale, to_jsonb(co) ->> 'collicurules' as rules
            from pg_collation co join pg_namespace n on n.oid = co.collnamespace where {ns} and {} and {}",
            not_extension("pg_collation", "co"),
            not_platform("co.collowner")
        ))
        .await?
    {
        let name = r.text("name");
        let id = format!("collation {name}");
        ids.collations.insert(oid(&r, "oid"), id.clone());
        let provider = match r.text("provider") {
            "i" => "icu",
            "b" => "builtin",
            _ => "libc",
        };
        let mut options = vec![format!("provider = {provider}")];
        match provider {
            "libc" => options.extend([format!("lc_collate = {}", literal(r.text("lc_collate"))), format!("lc_ctype = {}", literal(r.text("lc_ctype")))]),
            _ => options.push(format!("locale = {}", literal(r.text("locale")))),
        }
        if !r.flag("det") {
            options.push("deterministic = false".into());
        }
        if let Some(rules) = r.get("rules") {
            options.push(format!("rules = {}", literal(rules)));
        }
        let def = options.join(", ");
        s.add(Object { id, kind: Some(Kind::Collation), create: vec![format!("create collation {name} ({def})")], drop: vec![format!("drop collation {name}")], def, ..Object::default() });
    }

    // Types: enums, domains and ranges; composite types are relations, below.
    for r in db
        .rows(&format!(
            "select t.oid, format('%I.%I', n.nspname, t.typname) as name, t.typtype as kind,
              format('%s', (select json_agg(e.enumlabel order by e.enumsortorder) from pg_enum e where e.enumtypid = t.oid)) as labels,
              case when t.typtype = 'd' then format_type(t.typbasetype, t.typtypmod) end as base, t.typnotnull as notnull, t.typdefault as def,
              (select string_agg(format(' constraint %I %s', c.conname, pg_get_constraintdef(c.oid)), '' order by c.conname) from pg_constraint c where c.contypid = t.oid and c.contype = 'c' and c.convalidated) as checks,

              format('%s', (select json_agg(json_build_array(format('%I', c.conname), pg_get_constraintdef(c.oid)) order by c.conname) from pg_constraint c where c.contypid = t.oid and c.contype = 'c')) as checklist,
              case when t.typtype = 'd' and t.typcollation <> 0 and t.typcollation <> (select b.typcollation from pg_type b where b.oid = t.typbasetype)
                then (select format('%I.%I', cn.nspname, co.collname) from pg_collation co join pg_namespace cn on cn.oid = co.collnamespace where co.oid = t.typcollation) end as collation,
              case when t.typtype = 'r' then (select concat_ws(', ', 'subtype = ' || format_type(r.rngsubtype, null),
                  case when r.rngsubopc <> 0 and not (select o.opcdefault from pg_opclass o where o.oid = r.rngsubopc) then 'subtype_opclass = ' || (select format('%I.%I', on_.nspname, o.opcname) from pg_opclass o join pg_namespace on_ on on_.oid = o.opcnamespace where o.oid = r.rngsubopc) end,
                  case when r.rngcollation <> 0 and r.rngcollation <> (select st.typcollation from pg_type st where st.oid = r.rngsubtype) then 'collation = ' || (select format('%I.%I', cn.nspname, co.collname) from pg_collation co join pg_namespace cn on cn.oid = co.collnamespace where co.oid = r.rngcollation) end,
                  case when r.rngcanonical <> 0 then 'canonical = ' || format('%s', r.rngcanonical::regproc) end,
                  case when r.rngsubdiff <> 0 then 'subtype_diff = ' || format('%s', r.rngsubdiff::regproc) end,
                  (select 'multirange_type_name = ' || format('%I.%I', mn.nspname, m.typname) from pg_type m join pg_namespace mn on mn.oid = m.typnamespace where m.oid = r.rngmultitypid
                    and (mn.oid <> t.typnamespace or m.typname <> case when position('range' in t.typname) > 0 then overlay(t.typname placing 'multirange' from position('range' in t.typname) for 5) else t.typname || '_multirange' end))) from pg_range r where r.rngtypid = t.oid) end as range,
              {} as acl
            from pg_type t join pg_namespace n on n.oid = t.typnamespace
            where t.typtype in ('e', 'd', 'r') and {ns} and {} and {}",
            acl_in("t.typacl", 'T', "t.typowner", Some("t.typnamespace")),
            not_extension("pg_type", "t"),
            not_platform("t.typowner")
        ))
        .await?
    {
        let name = r.text("name");
        let id = format!("type {name}");
        ids.types.insert(oid(&r, "oid"), id.clone());
        // A domain's checks left unvalidated, which no `create domain` can make.
        let unvalidated: Vec<(String, String)> = serde_json::from_str::<Vec<(String, String)>>(r.text("checklist")).unwrap_or_default().into_iter().filter(|(_, d)| d.ends_with(" NOT VALID")).collect();
        let (def, create, change) = match r.text("kind") {
            "e" => {
                let labels: Vec<String> = serde_json::from_str(r.text("labels")).unwrap_or_default();
                let list = labels.iter().map(|l| literal(l)).collect::<Vec<_>>().join(", ");
                // A label removed or moved makes the type again, changing every column of it, which
                // blocks what is on them (the alterer's `remakes`); a label added blocks nothing.
                (format!("enum ({list})"), format!("create type {name} as enum ({list})"), Change::Alter { blocks: false })
            }
            "d" => {
                let def = format!(
                    "domain {}{}{}{}{}",
                    r.text("base"),
                    r.get("collation").map(|c| format!(" collate {c}")).unwrap_or_default(),
                    r.get("def").map(|d| format!(" default {d}")).unwrap_or_default(),
                    if r.flag("notnull") { " not null" } else { "" },
                    r.text("checks")
                );
                let unvalidated: String = unvalidated.iter().map(|(n, d)| format!(" constraint {n} {d}")).collect();
                (format!("{def}{unvalidated}"), format!("create {}", def.replacen("domain ", &format!("domain {name} as "), 1)), Change::Alter { blocks: false })
            }
            _ => (format!("range ({})", r.text("range")), format!("create type {name} as range ({})", r.text("range")), Change::Replace),
        };
        let mut extra = Vec::new();
        if r.text("kind") == "d" {
            // Its parts, which its alterer changes one by one.
            extra.push(format!("base {}{}", r.text("base"), r.get("collation").map(|c| format!(" collate {c}")).unwrap_or_default()));
            if let Some(d) = r.get("def") {
                extra.push(format!("default {d}"));
            }
            if r.flag("notnull") {
                extra.push("not null".into());
            }
            for check in serde_json::from_str::<Vec<(String, String)>>(r.text("checklist")).unwrap_or_default() {
                extra.push(format!("check {} {}", check.0, check.1));
            }
        }
        if r.text("kind") == "e" {
            for c in db
                .rows(&format!(
                    "select format('%I.%I', n.nspname, c.relname) as rel, format('%I', a.attname) as col, format_type(a.atttypid, a.atttypmod) as type, pg_get_expr(d.adbin, d.adrelid) as def,
                      a.attislocal and a.attinhcount = 0 as own, a.attgenerated <> '' as generated
                    from pg_attribute a join pg_class c on c.oid = a.attrelid join pg_namespace n on n.oid = c.relnamespace left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum
                    where c.relkind in ('r', 'p') and not a.attisdropped and a.attnum > 0
                      and (a.atttypid = {0} or a.atttypid = (select t.typarray from pg_type t where t.oid = {0}))
                    order by 1, 2",
                    r.text("oid")
                ))
                .await?
            {
                // A column a table has of its own converts with the type; one it holds from another
                // (a partition's, a child's) converts with that one's, and is kept all the same. A
                // generated column, which the server converts through no text, the plan makes again
                // around the type: it is carried for the labels its expression uses.
                if c.flag("generated") {
                    extra.push(format!("{GENERATED_COLUMN}{}{SEP}{}{SEP}{}{SEP}{}", c.text("rel"), c.text("col"), c.text("type"), c.text("def")));
                } else if c.flag("own") {
                    extra.push([c.text("rel"), c.text("col"), c.text("type"), c.text("def")].join(SEP));
                } else {
                    extra.push(format!("{HELD_COLUMN}{}{SEP}{}{SEP}{}{SEP}{}", c.text("rel"), c.text("col"), c.text("type"), c.text("def")));
                }
            }
        }
        // A check left unvalidated is added after the domain is made, which can't take one.
        let mut create = vec![create];
        create.extend(unvalidated.iter().map(|(n, d)| format!("alter domain {name} add constraint {n} {d}")));
        grants(&mut s, r.text("acl"), name, &id, if r.text("kind") == "d" { "domain" } else { "type" });
        s.add(Object { id, kind: Some(Kind::Type), def, create, drop: vec![format!("drop type {name}")], change, extra, ..Object::default() });
    }
    // A domain's checks are the domain's: what they call, it depends on.
    for r in db.rows("select co.oid, co.contypid from pg_constraint co where co.contypid <> 0").await? {
        if let Some(t) = ids.types.get(&oid(&r, "contypid")).cloned() {
            ids.constraints.insert(oid(&r, "oid"), t);
        }
    }

    // Sequences not owned by an identity column; the column a sequence is owned by is an object
    // of its own, made after the column.
    for r in db
        .rows(&format!(
            "select c.oid, format('%I.%I', n.nspname, c.relname) as name, format_type(s.seqtypid, null) as type, s.seqstart as start, s.seqincrement as inc,
              s.seqmin as min, s.seqmax as max, s.seqcache as cache, s.seqcycle as cycle, {} as acl,
              (select format('%I.%I.%I', tn.nspname, t.relname, a.attname) from pg_depend d join pg_class t on t.oid = d.refobjid join pg_namespace tn on tn.oid = t.relnamespace
                 join pg_attribute a on a.attrelid = d.refobjid and a.attnum = d.refobjsubid where d.classid = 'pg_class'::regclass and d.objid = c.oid and d.deptype = 'a') as owned,
              (select d.refobjid from pg_depend d where d.classid = 'pg_class'::regclass and d.objid = c.oid and d.deptype = 'a' and d.refobjsubid > 0) as owned_rel,
              (select d.refobjsubid from pg_depend d where d.classid = 'pg_class'::regclass and d.objid = c.oid and d.deptype = 'a' and d.refobjsubid > 0) as owned_att,
              c.relpersistence = 'u' as unlogged
            from pg_sequence s join pg_class c on c.oid = s.seqrelid join pg_namespace n on n.oid = c.relnamespace
            where {ns} and {} and {} and {kept_c}
              and not exists (select 1 from pg_depend d where d.classid = 'pg_class'::regclass and d.objid = c.oid and d.deptype = 'i')",
            acl_in("c.relacl", 's', "c.relowner", Some("c.relnamespace")),
            not_extension("pg_class", "c"),
            project_relation("c", "n")
        ))
        .await?
    {
        let name = r.text("name").to_string();
        let id = format!("sequence {name}");
        ids.class.insert(oid(&r, "oid"), id.clone());
        let options = format!(
            "as {} increment by {} minvalue {} maxvalue {} start with {} cache {}{}",
            r.text("type"),
            r.text("inc"),
            r.text("min"),
            r.text("max"),
            r.text("start"),
            r.text("cache"),
            if r.flag("cycle") { " cycle" } else { " no cycle" }
        );
        let goes_with = r.get("owned").map(|o| split_last(o)).map(|(t, c)| format!("column {t}.{c}"));
        s.add(Object {
            goes_with,
            id: id.clone(),
            kind: Some(Kind::Sequence),
            def: options.clone(),
            create: vec![format!("create sequence {name} {options}")],
            drop: vec![format!("drop sequence {name}")],
            change: Change::Alter { blocks: false },
            ..Object::default()
        });
        grants(&mut s, r.text("acl"), &name, &id, "sequence");
        // An unlogged sequence is set so after it is made, and logged again where the target's isn't.
        if r.flag("unlogged") {
            s.add(Object {
                id: format!("unlogged {id}"),
                kind: Some(Kind::ColumnSetting),
                owner: Some(id.clone()),
                def: "unlogged".into(),
                create: vec![format!("alter sequence {name} set unlogged")],
                drop: vec![format!("alter sequence {name} set logged")],
                change: Change::Alter { blocks: false },
                ..Object::default()
            });
        }
        if let Some(owned) = r.get("owned") {
            let column = { let (t, c) = split_last(owned); format!("column {t}.{c}") };
            s.add(Object {
                id: format!("owner {name}"),
                kind: Some(Kind::SequenceOwner),
                owner: Some(id),
                def: owned.to_string(),
                create: vec![format!("alter sequence {name} owned by {owned}")],
                drop: vec![format!("alter sequence {name} owned by none")],
                deps: [column].into_iter().collect(),
                change: Change::Replace,
                ..Object::default()
            });
            let _ = (r.get("owned_rel"), r.get("owned_att"));
        }
    }

    // Relations: tables, partitioned tables, views, materialized views, foreign tables, composite types.
    let mut relations: BTreeMap<u32, (String, String)> = BTreeMap::new();
    let table_am = crate::catalog::table_access_method(db.is_dsql());
    let rels = db
        .rows(&format!(
            "select c.oid, c.reltype, format('%I.%I', n.nspname, c.relname) as name, c.relkind as kind, c.relpersistence as persistence,
              c.relrowsecurity as rls, c.relforcerowsecurity as force,
              (select string_agg(o, ', ' order by o) from (select unnest(c.reloptions) as o union all select 'toast.' || unnest(tc.reloptions) from pg_class tc where tc.oid = c.reltoastrelid) x) as options,
              (select {table_am} from pg_am a where a.oid = c.relam) as am,
              pg_get_expr(c.relpartbound, c.oid) as bound,
              (select string_agg(format('%I.%I', pn.nspname, pc.relname), ', ' order by i.inhseqno) from pg_inherits i join pg_class pc on pc.oid = i.inhparent join pg_namespace pn on pn.oid = pc.relnamespace where i.inhrelid = c.oid) as parent,
              case when c.relkind = 'p' then pg_get_partkeydef(c.oid) end as partkey,
              (select format('%I.%I', tn.nspname, ty.typname) from pg_type ty join pg_namespace tn on tn.oid = ty.typnamespace where ty.oid = c.reloftype) as of_type,
              c.relispartition and exists (select 1 from pg_constraint fk where fk.contype = 'f' and fk.confrelid in (select a.relid from pg_partition_ancestors(c.oid) a where a.relid <> c.oid)) as referenced,
              case when c.relkind in ('v', 'm') then pg_get_viewdef(c.oid, false) end as view,
              {} as acl,
              (select {} from pg_type t where t.oid = c.reltype) as type_acl,
              obj_description(c.oid, 'pg_class') as comment,
              case when c.relkind in ('r', 'p') then case c.relreplident when 'f' then 'full' when 'n' then 'nothing'
                when 'i' then (select format('using index %I', ic.relname) from pg_index i join pg_class ic on ic.oid = i.indexrelid where i.indrelid = c.oid and i.indisreplident) end end as replica,
              (select i.indexrelid from pg_index i where i.indrelid = c.oid and i.indisreplident) as replica_index
            from pg_class c join pg_namespace n on n.oid = c.relnamespace
            where c.relkind in ('r', 'p', 'v', 'm', 'f', 'c') and {ns} and {} and {} and {kept_c}
              and not exists (select 1 from pg_depend e where e.classid = 'pg_type'::regclass and e.objid = c.reltype and e.deptype = 'e')",
            acl_in("c.relacl", 'r', "c.relowner", Some("c.relnamespace")),
            acl_in("t.typacl", 'T', "t.typowner", Some("t.typnamespace")),
            not_extension("pg_class", "c"),
            project_relation("c", "n")
        ))
        .await?;
    // A foreign table's server and options.
    let mut servers_of: BTreeMap<u32, String> = BTreeMap::new();
    for r in db
        .rows("select ft.ftrelid, format('%I', fs.srvname) as server, (select string_agg(format('%I %L', split_part(o, '=', 1), substr(o, strpos(o, '=') + 1)), ', ') from unnest(ft.ftoptions) o) as options from pg_foreign_table ft join pg_foreign_server fs on fs.oid = ft.ftserver")
        .await?
    {
        servers_of.insert(oid(&r, "ftrelid"), format!(" server {}{}", r.text("server"), r.get("options").map(|o| format!(" options ({o})")).unwrap_or_default()));
    }
    for r in &rels {
        let name = r.text("name").to_string();
        let kind = r.text("kind");
        let id = match kind {
            "v" | "m" => format!("view {name}"),
            "c" => format!("type {name}"),
            _ => format!("table {name}"),
        };
        ids.class.insert(oid(r, "oid"), id.clone());
        ids.types.insert(oid(r, "reltype"), id.clone());
        relations.insert(oid(r, "oid"), (id, kind.to_string()));
    }

    // The tables others inherit from (not partitioned ones), whose columns' defaults change on them
    // alone: each child keeps its own.
    let inherited_from: BTreeSet<String> = rels.iter().filter(|r| r.get("bound").is_none()).filter_map(|r| r.get("parent")).flat_map(names_in).collect();
    // The composite types tables are made of, whose attributes change on those tables too.
    let typed_by: BTreeSet<String> = rels.iter().filter_map(|r| r.get("of_type").map(String::from)).collect();
    let mut typed_tables: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in rels.iter().filter(|r| r.get("of_type").is_some()) {
        typed_tables.entry(r.text("of_type").to_string()).or_default().push(r.text("name").to_string());
    }

    // Constraints of tables (not the not-null ones Postgres 18 records, which the columns carry, and
    // not those a partition or a child takes from its parent, even where it declares one alike too),
    // and the indexes they own.
    let mut constraint_indexes: BTreeMap<u32, String> = BTreeMap::new();
    let mut inline_constraints: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mut keyed: BTreeSet<(u32, String)> = BTreeSet::new();
    let partitions: BTreeSet<u32> = rels.iter().filter(|r| r.get("bound").is_some() || r.text("kind") == "c").map(|r| oid(r, "oid")).collect();
    // Each table's own constraints and its copies of another's (a partition's of its table's, a
    // child's inherited checks), by name and definition: a table that joins or leaves another keeps
    // those the server carries across (`constraints_carried`).
    let mut constraint_lines: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let dsql = db.is_dsql();
    let constraint_def = crate::catalog::constraint_def(dsql);
    for r in db
        .rows(&format!(
            "select co.conrelid as reloid, format('%I', co.conname) as name, {constraint_def} as def,
              case when co.contype in ('p', 'u') then (select string_agg(o, ', ' order by o) from pg_class ic, unnest(ic.reloptions) o where ic.oid = co.conindid) end as index_options
            from pg_constraint co join pg_class c on c.oid = co.conrelid join pg_namespace n on n.oid = c.relnamespace
            where (not co.conislocal or co.coninhcount > 0) and co.contype in ('p', 'u', 'x', 'f', 'c') and {ns}",
        ))
        .await?
    {
        constraint_lines.entry(oid(&r, "reloid")).or_default().push(format!("{COPIED_CONSTRAINT}{}{SEP}{}", r.text("name"), with_index_options(r.text("def"), r.get("index_options"))));
    }
    for r in db
        .rows(&format!(
            "select co.oid, co.conindid, format('%I.%I', n.nspname, c.relname) as rel, c.oid as reloid, format('%I', co.conname) as name,
              {constraint_def} as def, co.condeferrable as deferrable, co.condeferred as deferred, co.convalidated as validated, co.contype as type,
              case when co.contype = 'f' then
                (select string_agg(format_type(a.atttypid, null)
                  || case when a.attcollation <> t.typcollation then ' collate ' || (select format('%I.%I', cn.nspname, cl.collname) from pg_collation cl join pg_namespace cn on cn.oid = cl.collnamespace where cl.oid = a.attcollation) else '' end, ', ' order by k.n) from unnest(co.conkey) with ordinality k(num, n) join pg_attribute a on a.attrelid = co.conrelid and a.attnum = k.num join pg_type t on t.oid = a.atttypid)
                || ' to ' || (select string_agg(format_type(a.atttypid, null)
                  || case when a.attcollation <> t.typcollation then ' collate ' || (select format('%I.%I', cn.nspname, cl.collname) from pg_collation cl join pg_namespace cn on cn.oid = cl.collnamespace where cl.oid = a.attcollation) else '' end, ', ' order by k.n) from unnest(co.confkey) with ordinality k(num, n) join pg_attribute a on a.attrelid = co.confrelid and a.attnum = k.num join pg_type t on t.oid = a.atttypid)
              end as linked,
              case when co.contype = 'f' then
                (select string_agg(format(E'\n-- computes %s %s as %s', side, k.n, encode(textsend(pg_get_expr(ad.adbin, ad.adrelid)), 'hex')), '' order by side, k.n)
                  from (select 'own' as side, co.conrelid as rel, co.conkey as keys union all select 'referenced', co.confrelid, co.confkey) s cross join lateral unnest(s.keys) with ordinality k(num, n)
                  join pg_attribute a on a.attrelid = s.rel and a.attnum = k.num join pg_attrdef ad on ad.adrelid = a.attrelid and ad.adnum = a.attnum where a.attgenerated = 's')
              end as computed,
              case when co.contype in ('p', 'u') then (select string_agg(o, ', ' order by o) from pg_class ic, unnest(ic.reloptions) o where ic.oid = co.conindid) end as index_options,
              case when co.contype in ('p', 'u', 'x') then (select format('%I.%I', inn.nspname, ic.relname) from pg_class ic join pg_namespace inn on inn.oid = ic.relnamespace where ic.oid = co.conindid) end as index_name,
              c.relkind = 'p' and co.contype in ('p', 'u', 'x') and not coalesce((select i.indisvalid from pg_index i where i.indexrelid = co.conindid), true) as alone
            from pg_constraint co join pg_class c on c.oid = co.conrelid join pg_namespace n on n.oid = c.relnamespace
            where co.contype not in ('n', 't') and co.conislocal and co.coninhcount = 0 and {ns} and {kept_c} and {} and {}
            order by co.contype, co.conname",
            project_relation("c", "n"),
            not_extension("pg_constraint", "co")
        ))
        .await?
    {
        let Some((table, _)) = relations.get(&oid(&r, "reloid")) else { continue };
        let (rel, name) = (r.text("rel"), r.text("name"));
        let id = format!("constraint {rel}.{name}");
        ids.constraints.insert(oid(&r, "oid"), id.clone());
        if oid(&r, "conindid") != 0 && matches!(r.text("type"), "p" | "u" | "x") {
            ids.class.insert(oid(&r, "conindid"), id.clone());
            constraint_indexes.insert(oid(&r, "conindid"), id.clone());
        }
        // The server's rendering says DEFERRABLE and NOT VALID itself, but not its index's storage
        // parameters, which are written after its columns.
        let def = with_index_options(r.text("def"), r.get("index_options"));
        // A new table's own constraints are written inside its create table; a foreign key, which
        // names another table, is a statement of its own after both exist.
        // A create table makes one index for keys alike (a primary key and a unique constraint on
        // its columns, or two unique ones), keeping the first: the second is added after it.
        let keys = |d: &str| d.trim_start_matches("PRIMARY KEY").trim_start_matches("UNIQUE").trim().to_string();
        let alike = matches!(r.text("type"), "p" | "u") && keyed.contains(&(oid(&r, "reloid"), keys(&def)));
        if matches!(r.text("type"), "p" | "u") {
            keyed.insert((oid(&r, "reloid"), keys(&def)));
        }
        // A key added to a partitioned table alone (`alter table only`), its index not yet valid:
        // added so again, its partitions' keys left as they are.
        let alone = r.flag("alone");
        let inline = r.text("type") != "f" && r.flag("validated") && !partitions.contains(&oid(&r, "reloid")) && !alike && !alone;
        if matches!(r.text("type"), "p" | "u" | "x" | "f" | "c") {
            constraint_lines.entry(oid(&r, "reloid")).or_default().push(format!("{OWN_CONSTRAINT}{id}{SEP}{name}{SEP}{def}"));
        }
        if inline {
            inline_constraints.entry(oid(&r, "reloid")).or_default().push(format!("constraint {name} {def}"));
        }
        // A foreign key holds while the values of the columns it links compare; a change of either
        // side's type, collation or stored expression makes it again around the change, so that
        // both columns can change between. A stored expression that goes keeps the values; each is
        // written as its text in hex, on one line that no line of it can stand in for.
        let linked = r.get("linked").map(|l| format!("\n-- links {l}{}", r.get("computed").unwrap_or_default())).unwrap_or_default();
        // A key's index storage parameters change in place on its index; anything else about it
        // makes it again.
        // A partitioned table's key index takes no options in place: it is made again.
        let partitioned = relations.get(&oid(&r, "reloid")).is_some_and(|(_, k)| k == "p");
        let (change, extra) = match r.get("index_name").filter(|_| !partitioned) {
            Some(index) => (Change::Alter { blocks: false }, vec![format!("{INDEX_OF}{index}"), format!("{INDEX_OPTIONS}{}", r.text("index_options"))]),
            None if dsql && matches!(r.text("type"), "c" | "f") => {
                let unvalidated = !r.flag("validated");
                (Change::Alter { blocks: false }, unvalidated.then(|| NOT_VALID.to_string()).into_iter().collect())
            }
            None => (Change::Replace, r.get("index_name").map(|i| format!("{INDEX_OF}{i}")).into_iter().collect()),
        };
        s.add(Object {
            inline,
            id,
            kind: Some(Kind::Constraint),
            owner: Some(table.clone()),
            def: format!("{def}{linked}{}", if alone { "\n(on its table alone)" } else { "" }),
            create: vec![format!("alter table {}{rel} add constraint {name} {def}", if alone { "only " } else { "" })],
            drop: vec![format!("alter table {rel} drop constraint {name}")],
            change,
            extra,
            ..Object::default()
        });
    }

    // Columns, by relation.
    let mut columns: BTreeMap<u32, Vec<Row>> = BTreeMap::new();
    let compressed = crate::catalog::compressed(db.is_dsql());
    for r in db
        .rows(&format!(
            "select a.attrelid as rel, a.attnum as num, format('%I', a.attname) as name, format_type(a.atttypid, a.atttypmod) as type, a.attnotnull as notnull,
              pg_get_expr(d.adbin, d.adrelid) as def, d.oid as defoid, a.attidentity as identity, {} as identity_options, a.attgenerated as generated, a.attislocal as local, a.attinhcount > 0 as inherited,
              (select format('%I.%I', sn.nspname, sc.relname) from pg_depend sd join pg_class sc on sc.oid = sd.objid join pg_namespace sn on sn.oid = sc.relnamespace
                where sd.classid = 'pg_class'::regclass and sd.refclassid = 'pg_class'::regclass and sd.refobjid = a.attrelid and sd.refobjsubid = a.attnum and sd.deptype = 'i') as identity_name,
              (select sc.relname from pg_depend sd join pg_class sc on sc.oid = sd.objid
                where sd.classid = 'pg_class'::regclass and sd.refclassid = 'pg_class'::regclass and sd.refobjid = a.attrelid and sd.refobjsubid = a.attnum and sd.deptype = 'i' and sc.relnamespace = c.relnamespace) as identity_own_name,
              case when a.attcollation <> t.typcollation then (select format('%I.%I', cn.nspname, co.collname) from pg_collation co join pg_namespace cn on cn.oid = co.collnamespace where co.oid = a.attcollation) end as collation,
              col_description(a.attrelid, a.attnum) as comment, {} as nn_valid, {} as acl,
              (select format('%I.%I', sn.nspname, sc.relname) || chr(31) || case when sc.relpersistence <> c.relpersistence then sc.relpersistence::text else '' end || chr(31) || coalesce(obj_description(sc.oid, 'pg_class'), '')
                from pg_depend sd join pg_class sc on sc.oid = sd.objid join pg_namespace sn on sn.oid = sc.relnamespace
                where sd.classid = 'pg_class'::regclass and sd.refclassid = 'pg_class'::regclass and sd.refobjid = a.attrelid and sd.refobjsubid = a.attnum and sd.deptype = 'i' and a.attidentity <> '') as identity_sequence,
              case when a.attstorage <> t.typstorage then case a.attstorage when 'p' then 'plain' when 'e' then 'external' when 'm' then 'main' else 'extended' end end as storage,
              case t.typstorage when 'p' then 'plain' when 'e' then 'external' when 'm' then 'main' else 'extended' end as type_storage,
              case when {compressed} then case a.attcompression when 'p' then 'pglz' when 'l' then 'lz4' end end as compression,
              case when coalesce(a.attstattarget, -1) >= 0 then a.attstattarget end as stattarget,
              (select string_agg(o, ', ' order by o) from unnest(a.attoptions) o where left(o, 10) = 'n_distinct') as attoptions,
              case when a.attfdwoptions is not null then {} end as fdwoptions
            from pg_attribute a join pg_class c on c.oid = a.attrelid join pg_namespace n on n.oid = c.relnamespace join pg_type t on t.oid = a.atttypid
            left join pg_attrdef d on d.adrelid = a.attrelid and d.adnum = a.attnum
            where a.attnum > 0 and not a.attisdropped and c.relkind in ('r', 'p', 'v', 'm', 'f', 'c') and {ns} and {} and {} and {kept_c}
            order by a.attrelid, a.attnum",
            // Postgres 18 records a column's NOT NULL as a constraint, which may be kept from the
            // table's children (NO INHERIT).
            crate::catalog::identity_options("a", db.is_dsql()),
            if version >= 180000 {
                "coalesce((select co.connoinherit from pg_constraint co where co.conrelid = a.attrelid and co.contype = 'n' and co.conkey = array[a.attnum]), false) as noinherit,
                  (select format('%I', co.conname) from pg_constraint co where co.conrelid = a.attrelid and co.contype = 'n' and co.conkey = array[a.attnum]) as nn_name,
                  coalesce((select co.convalidated from pg_constraint co where co.conrelid = a.attrelid and co.contype = 'n' and co.conkey = array[a.attnum]), true)"
            } else {
                "false as noinherit, null as nn_name, true"
            },
            acl("a.attacl", 'c', "c.relowner"),
            option_pairs("a.attfdwoptions"),
            not_extension("pg_class", "c"),
            project_relation("c", "n")
        ))
        .await?
    {
        columns.entry(oid(&r, "rel")).or_default().push(r);
    }

    // Each table's columns' defaults and not nulls, by name: a partition's that differ are its own.
    let names: BTreeMap<u32, String> = rels.iter().map(|r| (oid(r, "oid"), r.text("name").to_string())).collect();
    let mut column_states: BTreeMap<(String, String), (Option<String>, bool)> = BTreeMap::new();
    // Each generated column's expression, which a partition may give otherwise.
    let mut generations: BTreeMap<(String, String), String> = BTreeMap::new();
    for (rel, cols) in &columns {
        for c in cols {
            let key = (names.get(rel).cloned().unwrap_or_default(), c.text("name").to_string());
            if !c.text("generated").is_empty() {
                generations.insert(key.clone(), c.text("def").to_string());
            }
            column_states.insert(key, (c.get("def").filter(|_| c.text("generated").is_empty()).map(String::from), c.flag("notnull")));
        }
    }
    for r in &rels {
        let rel = oid(r, "oid");
        let name = r.text("name").to_string();
        let kind = r.text("kind");
        let id = relations[&rel].0.clone();
        let cols = columns.remove(&rel).unwrap_or_default();
        let partition = r.get("bound").is_some();
        let mut col_defs = Vec::new();
        let mut detach: Option<String> = None;
        // A composite type's attributes in order, each its name and definition.
        let mut members: Vec<(String, String)> = Vec::new();
        // What a partition says of its columns where its parent says otherwise.
        let mut overrides = Vec::new();
        let mut later: Vec<String> = Vec::new();
        // Its columns, each with what holds it and the statement that adds it, which its alterer
        // writes for a table that is to take them from another (`columns_joined`, `columns_left`).
        let mut table_columns: Vec<String> = Vec::new();
        // The columns of a name the table's parents have, one per parent that has it.
        let parents = r.get("parent").map(names_in).unwrap_or_default();
        // A composite type a table is of changes its attributes there too.
        let cascade = if kind == "c" && typed_by.contains(&name) { " cascade" } else { "" };
        let holders = |column: &str| -> BTreeSet<String> {
            let mut held: BTreeSet<String> = parents.iter().filter(|p| column_states.contains_key(&((*p).clone(), column.to_string()))).map(|p| format!("column {p}.{column}")).collect();
            if held.is_empty() {
                held.extend(parents.first().map(|p| format!("column {p}.{column}")));
            }
            held
        };
        for c in &cols {
            let col_id = format!("column {name}.{}", c.text("name"));
            let target = if matches!(kind, "v" | "m") { id.clone() } else { col_id.clone() };
            ids.column.insert((rel, c.text("num").parse().unwrap_or(0)), target.clone());
            if let Some(d) = c.get("defoid") {
                ids.attrdefs.insert(d.parse().unwrap_or(0), col_id.clone());
            }
            if let (Some(comment), true) = (c.get("comment"), true) {
                let on = if kind == "c" { format!("column {name}.{}", c.text("name")) } else { format!("column {name}.{}", c.text("name")) };
                s.add(Object {
                    id: format!("comment {col_id}"),
                    kind: Some(Kind::Comment),
                    owner: Some(if matches!(kind, "v" | "m") { id.clone() } else { col_id.clone() }),
                    def: comment.to_string(),
                    create: vec![format!("comment on {on} is {}", literal(comment))],
                    drop: vec![format!("comment on {on} is null")],
                    change: Change::Alter { blocks: false },
                    ..Object::default()
                });
            }
            if kind != "c" {
                column_grants(&mut s, c.text("acl"), &name, c.text("name"), &target);
            }
            // How the column's values are kept and how closely the planner samples them, where not
            // its type's defaults.
            if matches!(kind, "r" | "p" | "m" | "f") {
                let at = format!("alter {} {name} alter column {}", match kind { "m" => "materialized view", "f" => "foreign table", _ => "table" }, c.text("name"));
                // Its attribute options Postgres documents (`n_distinct`, `n_distinct_inherited`), set
                // as a list and reset by their names; a server may keep others of its own.
                if let Some(options) = c.get("attoptions").filter(|o| !o.is_empty()) {
                    let keys: Vec<&str> = options.split(", ").filter_map(|o| o.split('=').next()).collect();
                    s.add(Object {
                        id: format!("options {col_id}"),
                        kind: Some(Kind::ColumnSetting),
                        owner: Some(if matches!(kind, "m") { id.clone() } else { col_id.clone() }),
                        def: options.to_string(),
                        create: vec![format!("{at} set ({options})")],
                        drop: vec![format!("{at} reset ({})", keys.join(", "))],
                        change: Change::Replace,
                        ..Object::default()
                    });
                }
                // A foreign table column's options for its wrapper (`column_name 'b'`), added as a list
                // and dropped by their names.
                if let Some(options) = c.get("fdwoptions").filter(|_| kind == "f") {
                    let pairs: Vec<(String, String)> = serde_json::from_str(options).unwrap_or_default();
                    s.add(Object {
                        id: format!("wrapper options {col_id}"),
                        kind: Some(Kind::ColumnSetting),
                        owner: Some(col_id.clone()),
                        def: options.to_string(),
                        create: options_change(&[], &pairs).map(|o| format!("{at} {o}")).into_iter().collect(),
                        drop: options_change(&pairs, &[]).map(|o| format!("{at} {o}")).into_iter().collect(),
                        change: Change::Replace,
                        ..Object::default()
                    });
                }
                for (what, value, default) in [("storage", c.get("storage"), c.text("type_storage").to_string()), ("compression", c.get("compression"), "default".into()), ("statistics", c.get("stattarget"), "-1".into())] {
                    let Some(value) = value else { continue };
                    s.add(Object {
                        id: format!("{what} {col_id}"),
                        kind: Some(Kind::ColumnSetting),
                        owner: Some(if matches!(kind, "m") { id.clone() } else { col_id.clone() }),
                        def: value.to_string(),
                        create: vec![format!("{at} set {what} {value}")],
                        drop: vec![format!("{at} set {what} {default}")],
                        change: Change::Alter { blocks: false },
                        ..Object::default()
                    });
                }
            }
            // A view's column default, which an insert through the view takes: set on the view, and
            // what it calls is what the default needs.
            if let (Some(default), "v") = (c.get("def"), kind) {
                let at = format!("alter view {name} alter column {}", c.text("name"));
                let default_id = format!("default {col_id}");
                if let Some(d) = c.get("defoid") {
                    ids.attrdefs.insert(d.parse().unwrap_or(0), default_id.clone());
                }
                s.add(Object {
                    id: default_id,
                    kind: Some(Kind::ColumnSetting),
                    owner: Some(id.clone()),
                    def: default.to_string(),
                    create: vec![format!("{at} set default {default}")],
                    drop: vec![format!("{at} drop default")],
                    change: Change::Alter { blocks: false },
                    ..Object::default()
                });
            }
            if matches!(kind, "v" | "m") {
                continue;
            }
            // A not null left unvalidated (Postgres 18), which no column definition can write: the
            // column is made without it, and it is added after, by its name, not valid.
            let unvalidated = c.flag("notnull") && !c.flag("nn_valid") && !c.flag("noinherit");
            let full = column_def(c, kind == "c");
            // An identity's sequence named otherwise than Postgres would name it (in another schema,
            // or not as `makeObjectName` makes it of the table's and the column's names) is made under
            // its name; which name it has is no part of the definition compared.
            let identity_name = c.get("identity_name").filter(|_| c.get("identity_own_name").is_none_or(|own| own != declared::object_name(&unquoted(split_last(&name).1), Some(&unquoted(c.text("name"))), "seq")));
            let named = identity_name.map(|n| named_identity(&full, n)).unwrap_or_else(|| full.clone());
            // A not null of its own with a name of no form Postgres gives one (`constraint
            // a_required not null`) is made under that name. One of that form is Postgres's,
            // whichever table and column it was made for, and is left out.
            let declared = c.get("nn_name").filter(|n| matches!(kind, "r" | "p") && !c.flag("inherited") && !made_not_null(n)).map(String::from);
            // One left unvalidated is added after, by its name, as below.
            let named = name_not_null(named, declared.as_deref().filter(|_| !unvalidated));
            let made = if unvalidated { named.trim_end_matches(" not null").to_string() } else { named.clone() };
            // Under its name where the schema names it; one of Postgres's form Postgres names again.
            let add_not_null = match c.get("nn_name").filter(|n| !made_not_null(n)) {
                Some(nn) => format!("alter table {name} add constraint {nn} not null {} not valid", c.text("name")),
                None => format!("alter table {name} add not null {} not valid", c.text("name")),
            };
            if unvalidated {
                later.push(add_not_null.clone());
            }
            let held = if r.get("of_type").is_some() {
                "typed"
            } else if c.flag("local") {
                "own"
            } else if partition {
                "partition"
            } else {
                "inherited"
            };
            // A not null under the name it has (a parent's), which the column added keeps, where the
            // schema names it.
            let added = match c.get("nn_name") {
                Some(nn) if declared.is_none() && !made_not_null(nn) && made.ends_with(" not null") => format!("{} constraint {nn} not null", made.trim_end_matches(" not null")),
                _ => made.clone(),
            };
            let from_parent = if c.flag("inherited") || partition { "inherited" } else { "" };
            table_columns.push(format!("{TABLE_COLUMN}{col_id}{SEP}{held}{SEP}{}{SEP}alter table {name} add column {} {added}{SEP}{}{SEP}{from_parent}{SEP}{}{SEP}{}", c.text("name"), c.text("name"), c.text("nn_name"), if c.flag("notnull") { "not null" } else { "" }, if c.text("generated").is_empty() { "" } else { "generated" }));
            // Each column below changes in place. Only a change of its type or collation is refused
            // under a view, rule, policy or trigger on it, which the alterer's `remakes` says; a
            // default, a not null, an identity or a generated expression changes under them.
            // A typed table's columns are its type's attributes, made, changed and dropped through
            // the type; a default or a not null of one is the table's own, written `with options`.
            if let Some(ty) = r.get("of_type") {
                let own = made.strip_prefix(c.text("type")).unwrap_or_default().trim();
                if !own.is_empty() {
                    col_defs.push(format!("{} with options {own}", c.text("name")));
                }
                let at = format!("alter table {name} alter column {}", c.text("name"));
                s.add(Object {
                    id: col_id,
                    kind: Some(Kind::Column),
                    owner: Some(id.clone()),
                    def: if unvalidated { format!("{full} not valid") } else { full.clone() },
                    // Where the type gains the attribute under the table, what the table says of it.
                    create: [c.get("def").filter(|_| c.text("generated").is_empty() && c.text("identity").is_empty()).map(|d| format!("{at} set default {d}")), c.flag("notnull").then(|| format!("{at} set not null"))].into_iter().flatten().collect(),
                    inline: true,
                    change: Change::Alter { blocks: false },
                    extra: std::iter::once(TYPED.to_string()).chain(c.get("nn_name").map(|n| format!("not null name {n}"))).collect(),
                    deps: [format!("column {ty}.{}", c.text("name"))].into_iter().collect(),
                    ..Object::default()
                });
                continue;
            }
            // A column a table inherits is no part of its statement unless the table declares it
            // too: a partition's, or an inheriting table's, comes from its parent.
            if c.flag("local") {
                col_defs.push(format!("{} {made}", c.text("name")));
                members.push((c.text("name").to_string(), made.clone()));
            }
            // A default beside an identity (a child's, of its parent's sequence), which the column's
            // statements can't write: dropped where the target has none.
            let beside = !c.text("identity").is_empty() && c.get("def").is_some();
            // The not null's own name is no part of the definition the column is compared by, but a
            // change of it is one.
            let def = format!(
                "{}{}{}",
                if unvalidated { format!("{full} not valid") } else { full.clone() },
                if beside { format!("{CALLS}(a default beside its identity)") } else { String::new() },
                declared.as_ref().map(|n| format!("{NOT_NULL_NAMED}{n}")).unwrap_or_default()
            );
            if c.flag("local") {
                let caution = (c.flag("notnull") && c.get("def").is_none() && c.text("identity").is_empty() && kind != "c")
                    .then(|| format!("{} is not null with no default, so adding it fails on a table that has rows: give it a default, or add it nullable, fill it, then set not null", c.text("name")));
                s.add(Object {
                    caution,
                    id: col_id,
                    kind: Some(Kind::Column),
                    owner: Some(id.clone()),
                    def: def.clone(),
                    create: if c.flag("inherited") && !partition && kind != "c" {
                        // One a parent has too, which the parent's own column, added in the same plan,
                        // makes on the table already: added where it isn't, then given what it
                        // declares of its own.
                        let at = format!("alter table {name} alter column {}", c.text("name"));
                        let mut out = vec![format!("alter table {name} add column if not exists {} {made}", c.text("name"))];
                        if let Some(d) = c.get("def").filter(|_| c.text("generated").is_empty() && c.text("identity").is_empty()) {
                            out.push(format!("{at} set default {d}"));
                        }
                        if c.flag("notnull") && !unvalidated {
                            out.push(format!("{at} set not null"));
                        }
                        out.extend(unvalidated.then(|| add_not_null.clone()));
                        out
                    } else {
                        [Some(if kind == "c" { format!("alter type {name} add attribute {} {made}{cascade}", c.text("name")) } else { format!("alter table {name} add column {} {made}", c.text("name")) }), unvalidated.then(|| add_not_null.clone())].into_iter().flatten().collect()
                    },
                    extra: c
                        .get("nn_name")
                        .map(|n| format!("not null name {n}"))
                        .into_iter()
                        .chain(c.get("nn_name").map(|_| format!("attribute {}", c.text("num"))))
                        .chain(identity_name.map(|n| format!("{IDENTITY_SEQUENCE}{n}")))
                        .chain(c.get("identity_name").map(|n| format!("{IDENTITY_SEQUENCE_IS}{n}")))
                        .chain((kind == "p").then(|| "partitioned".to_string()))
                        .chain((!c.text("generated").is_empty()).then(|| super::GENERATED.to_string()))
                        .chain((c.flag("inherited") && !partition).then(|| "inherited".to_string()))
                        .chain((kind == "f").then(|| "foreign".to_string()))
                        .chain((!cascade.is_empty()).then(|| CASCADE.to_string()))
                        .chain(typed_tables.get(&name).into_iter().flatten().filter(|_| kind == "c").map(|t| format!("{TYPED_TABLE}{t}{SEP}{name}{SEP}{}", column_states.get(&(t.clone(), c.text("name").to_string())).is_some_and(|(d, _)| d.is_some()))))
                        .chain((kind == "r" && inherited_from.contains(&name)).then(|| INHERITED_FROM.to_string()))
                        .chain((c.flag("inherited") && !partition).then(|| format!("{PARENTS}{}", r.text("parent"))))
                        .chain(r.get("parent").filter(|_| !partition).map(|p| format!("{TABLE_PARENTS}{p}")))
                        .collect(),
                    // A column a parent has too changes type with the parent's, before its own change.
                    deps: if c.flag("inherited") && !partition { holders(c.text("name")) } else { BTreeSet::new() },
                    drop: vec![if kind == "c" { format!("alter type {name} drop attribute {}{cascade}", c.text("name")) } else { format!("alter table {name} drop column {}", c.text("name")) }],
                    inline: true,
                    change: Change::Alter { blocks: false },
                    ..Object::default()
                });
                // Its identity's sequence, logged otherwise than its table or commented, which the
                // identity makes as its table is: set on it after, the sequence found through the
                // column as the statement runs, since a column renamed keeps the sequence's name.
                if let Some((_, rest)) = c.get("identity_sequence").and_then(|v| v.split_once('\u{1f}')) {
                    let (persistence, comment) = rest.split_once('\u{1f}').unwrap_or((rest, ""));
                    let owner = format!("column {name}.{}", c.text("name"));
                    let sequence = format!("pg_get_serial_sequence({}, {})", literal(&name), literal(&unquoted(c.text("name"))));
                    let on_it = |statement: &str, arg: &str| dollar_block(&format!("begin execute format({}, {sequence}{arg}); end", literal(statement)));
                    if !persistence.is_empty() {
                        let (now, back) = if persistence == "u" { ("unlogged", "logged") } else { ("logged", "unlogged") };
                        s.add(Object {
                            id: format!("persistence identity {owner}"),
                            kind: Some(Kind::ColumnSetting),
                            owner: Some(owner.clone()),
                            def: now.into(),
                            create: vec![on_it(&format!("alter sequence %s set {now}"), "")],
                            drop: vec![on_it(&format!("alter sequence %s set {back}"), "")],
                            ..Object::default()
                        });
                    }
                    if !comment.is_empty() {
                        s.add(Object {
                            id: format!("comment identity {owner}"),
                            kind: Some(Kind::Comment),
                            owner: Some(owner.clone()),
                            def: comment.to_string(),
                            create: vec![on_it("comment on sequence %s is %L", &format!(", {}", literal(comment)))],
                            drop: vec![on_it("comment on sequence %s is null", "")],
                            change: Change::Alter { blocks: false },
                            ..Object::default()
                        });
                    }
                }
            } else if r.get("parent").is_some() && !partition {
                // A column a table only inherits is its parents', made, changed and dropped with
                // them: an object with no statement of its own, so that a table that starts or stops
                // inheriting keeps the column and its values, but for a default or a not null of its
                // own. A table that takes a parent adds the columns it lacks first, and one that
                // leaves a parent drops those it no longer has after, as its alterer writes.
                s.add(Object {
                    id: col_id,
                    kind: Some(Kind::Column),
                    owner: Some(id.clone()),
                    def: def.clone(),
                    inline: true,
                    change: Change::Alter { blocks: false },
                    extra: vec!["inherited".to_string(), format!("{PARENTS}{}", r.text("parent")), format!("{TABLE_PARENTS}{}", r.text("parent"))],
                    deps: holders(c.text("name")),
                    ..Object::default()
                });
            } else if partition {
                // A partition's column is its parent's, made, changed and dropped with it: an
                // object with no statement of its own, so that a partition detached keeps it, but
                // for a default or a not null of its own.
                let parent = r.get("parent").and_then(|p| column_states.get(&(p.to_string(), c.text("name").to_string())));
                let mine = (c.get("def").filter(|_| c.text("generated").is_empty()).map(String::from), c.flag("notnull"));
                if let Some((default, not_null)) = parent {
                    let mut said = Vec::new();
                    if mine.0 != *default {
                        match &mine.0 {
                            Some(d) => said.push(format!("default {d}")),
                            // A default the parent has and the partition doesn't is dropped after it is made.
                            None => later.push(format!("alter table {name} alter column {} drop default", c.text("name"))),
                        }
                    }
                    if mine.1 && !not_null {
                        said.push("not null".to_string());
                    }
                    // A generation expression of its own, which a partition made takes with it.
                    let parent_expression = r.get("parent").and_then(|p| generations.get(&(p.to_string(), c.text("name").to_string())));
                    if !c.text("generated").is_empty() && parent_expression.is_some_and(|e| c.text("def") != e.as_str()) {
                        said.insert(0, format!("generated always as ({}) {}", c.text("def"), if c.text("generated") == "s" { "stored" } else { "virtual" }));
                    }
                    if !said.is_empty() {
                        overrides.push(format!("{} {}", c.text("name"), said.join(" ")));
                    }
                }
                // A generation expression of its own, which a column made again on its table leaves
                // the table's: set again after.
                let own_expression = r
                    .get("parent")
                    .and_then(|p| generations.get(&(p.to_string(), c.text("name").to_string())))
                    .filter(|parent| !c.text("generated").is_empty() && c.text("def") != parent.as_str())
                    .map(|_| {
                        if version >= 170000 {
                            format!("alter table {name} alter column {} set expression as ({})", c.text("name"), c.text("def"))
                        } else {
                            // Before Postgres 17 nothing sets it again: the migration stops rather than
                            // leave the partition computing its table's.
                            let why = format!("Postgres before 17 can't give {name}.{} its own generation expression again", c.text("name"));
                            dollar_block(&format!("begin raise exception using message = {}; end", literal(&why)))
                        }
                    });
                s.add(Object {
                    id: col_id,
                    kind: Some(Kind::Column),
                    owner: Some(id.clone()),
                    def: def.clone(),
                    create: own_expression.into_iter().collect(),
                    inline: true,
                    change: Change::Alter { blocks: false },
                    extra: std::iter::once("partition".to_string()).chain((kind == "p").then(|| "partitioned".to_string())).chain(c.get("nn_name").map(|n| format!("not null name {n}"))).collect(),
                    deps: r.get("parent").map(|p| format!("column {p}.{}", c.text("name"))).into_iter().collect(),
                    ..Object::default()
                });
            }
        }
        col_defs.extend(inline_constraints.remove(&rel).unwrap_or_default());
        let options = r.get("options").map(|o| format!(" with ({o})")).unwrap_or_default();
        // Its TOAST table's options, kept by that table, which a table without one keeps nothing of:
        // set apart, after the columns that may make it.
        let (toast, own_options): (Vec<&str>, Vec<&str>) = r.text("options").split(", ").filter(|o| !o.is_empty()).partition(|o| o.starts_with("toast."));
        if !toast.is_empty() && matches!(kind, "r" | "p" | "m") {
            let keys: Vec<&str> = toast.iter().filter_map(|o| o.split('=').next()).collect();
            let on = if kind == "m" { "materialized view" } else { "table" };
            s.add(Object {
                id: format!("toast options {id}"),
                kind: Some(Kind::ColumnSetting),
                owner: Some(id.clone()),
                def: toast.join(", "),
                create: vec![format!("alter {on} {name} set ({})", toast.join(", "))],
                drop: vec![format!("alter {on} {name} reset ({})", keys.join(", "))],
                inline: true,
                after: cols.iter().map(|c| format!("column {name}.{}", c.text("name"))).collect(),
                ..Object::default()
            });
        }
        // The storage, where it is not the heap: `using columnar` and the like.
        let using = r.get("am").map(|am| format!(" using {am}")).unwrap_or_default();
        let mut extra = Vec::new();
        let (def, create, drop) = match kind {
            "v" => {
                let body = r.text("view").trim().trim_end_matches(';').to_string();
                (format!("view{options} as {body}"), format!("create view {name}{options} as\n{body}"), format!("drop view {name}"))
            }
            "m" => {
                let body = r.text("view").trim().trim_end_matches(';').to_string();
                (format!("materialized view{using}{options} as {body}"), format!("create materialized view {name}{using}{options} as\n{body}"), format!("drop materialized view {name}"))
            }
            // Its attributes' order, which an attribute added goes to the end of.
            "c" => {
                extra.extend(members.iter().map(|(n, d)| format!("{MEMBER}{n}{SEP}{d}")));
                if typed_by.contains(&name) {
                    extra.push(TYPED_BY.to_string());
                }
                (format!("composite ({})", members.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ")), format!("create type {name} as (\n  {}\n)", col_defs.join(",\n  ")), format!("drop type {name}"))
            }
            _ => {
                let unlogged = if r.text("persistence") == "u" { "unlogged " } else { "" };
                let foreign = if kind == "f" { "foreign " } else { "" };
                let head = format!("create {unlogged}{foreign}table {name}");
                let body = match (r.get("bound"), r.get("parent")) {
                    _ if r.get("of_type").is_some() && col_defs.is_empty() => format!("{head} of {}", r.text("of_type")),
                    _ if r.get("of_type").is_some() => format!("{head} of {} (\n  {}\n)", r.text("of_type"), col_defs.join(",\n  ")),
                    (Some(bound), Some(parent)) if overrides.is_empty() => format!("{head} partition of {parent} {bound}"),
                    (Some(bound), Some(parent)) => format!("{head} partition of {parent} (\n  {}\n) {bound}", overrides.join(",\n  ")),
                    (None, Some(parent)) => format!("{head} (\n  {}\n) inherits ({parent})", col_defs.join(",\n  ")),
                    _ => format!("{head} (\n  {}\n)", col_defs.join(",\n  ")),
                };
                let partkey = r.get("partkey").map(|k| format!(" partition by {k}")).unwrap_or_default();
                let server = servers_of.get(&rel).cloned().unwrap_or_default();
                // Its parts, which its alterer changes one by one.
                extra.push(format!("shape {foreign}table{partkey}{server}"));
                extra.push(format!("persistence {}", if unlogged.is_empty() { "logged" } else { "unlogged" }));
                extra.push(format!("options {}", own_options.join(", ")));
                extra.push(format!("access method {}", r.get("am").unwrap_or("heap")));
                match (r.get("bound"), r.get("parent")) {
                    (Some(bound), Some(parent)) => extra.push(format!("partition of {parent} {bound}")),
                    (None, Some(parent)) => extra.push(format!("inherits {parent}")),
                    _ => {}
                }
                if let Some(ty) = r.get("of_type") {
                    extra.push(format!("of {ty}"));
                }
                // A partition of a table a foreign key references leaves it first: the key's own
                // part on the partition stops its drop.
                if let Some(parent) = r.get("parent").filter(|_| r.flag("referenced")) {
                    detach = Some(format!("alter table {parent} detach partition {name}"));
                }
                let drop = format!("drop {foreign}table {name}");
                (extra.join("\n"), format!("{body}{partkey}{using}{server}{options}"), drop)
            }
        };
        let object_kind = match kind {
            "v" | "m" => Kind::View,
            "c" => Kind::Type,
            _ => Kind::Table,
        };
        // Its columns and constraints are carried, not compared: each is compared as itself.
        if object_kind == Kind::Table {
            extra.extend(table_columns.drain(..));
            extra.extend(constraint_lines.remove(&rel).unwrap_or_default());
        }
        // A table's own properties change in place, and so does a composite type's order of
        // attributes; a view is replaced.
        let change = if object_kind == Kind::View { Change::Replace } else { Change::Alter { blocks: false } };
        let mut create = vec![create];
        create.extend(later);
        let drop = detach.take().into_iter().chain([drop]).collect();
        s.add(Object { id: id.clone(), kind: Some(object_kind), def, create, drop, change, extra, ..Object::default() });
        // Row-level security, enabled, forced on the table's owner, or both: each is set on its own.
        if r.flag("rls") || r.flag("force") {
            s.add(Object {
                id: format!("rls {name}"),
                kind: Some(Kind::Rls),
                owner: Some(id.clone()),
                def: [r.flag("rls").then_some("enable"), r.flag("force").then_some("force")].into_iter().flatten().collect::<Vec<_>>().join(" "),
                create: [r.flag("rls").then(|| format!("alter table {name} enable row level security")), r.flag("force").then(|| format!("alter table {name} force row level security"))].into_iter().flatten().collect(),
                drop: [r.flag("rls").then(|| format!("alter table {name} disable row level security")), r.flag("force").then(|| format!("alter table {name} no force row level security"))].into_iter().flatten().collect(),
                change: Change::Alter { blocks: false },
                ..Object::default()
            });
        }
        // A composite type's privileges are its type's.
        if kind == "c" {
            grants(&mut s, r.text("type_acl"), &name, &id, "type");
        } else {
            grants(&mut s, r.text("acl"), &name, &id, "table");
        }
        if let Some(comment) = r.get("comment") {
            let on = table_word(kind);
            s.add(Object {
                id: format!("comment {id}"),
                kind: Some(Kind::Comment),
                owner: Some(id.clone()),
                def: comment.to_string(),
                create: vec![format!("comment on {on} {name} is {}", literal(comment))],
                drop: vec![format!("comment on {on} {name} is null")],
                change: Change::Alter { blocks: false },
                ..Object::default()
            });
        }
    }

    // Grants on an identity column's sequence, which goes with the column.
    for r in db
        .rows(&format!(
            "select format('%I.%I', n.nspname, q.relname) as name, d.refobjid as rel, d.refobjsubid as att, {} as acl
            from pg_class q join pg_namespace n on n.oid = q.relnamespace
              join pg_depend d on d.classid = 'pg_class'::regclass and d.objid = q.oid and d.deptype = 'i' and d.refclassid = 'pg_class'::regclass and d.refobjsubid > 0
            where q.relkind = 'S' and {ns}",
            acl_in("q.relacl", 's', "q.relowner", Some("q.relnamespace"))
        ))
        .await?
    {
        let Some(column) = ids.column.get(&(oid(&r, "rel"), r.text("att").parse().unwrap_or(0))).cloned() else { continue };
        grants(&mut s, r.text("acl"), r.text("name"), &column, "sequence");
    }

    let index_def = crate::catalog::index_def(db.is_dsql());
    let indexes = db
        .rows(&format!(
            "select i.indexrelid as oid, i.indrelid as rel, format('%I.%I', n.nspname, c.relname) as name, {index_def} as def,
              (select h.inhparent from pg_inherits h where h.inhrelid = i.indexrelid) as parent,
              exists (select 1 from pg_constraint co where co.conindid = i.indexrelid) as keyed,
              exists (select 1 from pg_inherits h where h.inhparent = i.indexrelid) as attached,
              (select pi.indisvalid from pg_inherits h join pg_index pi on pi.indexrelid = h.inhparent where h.inhrelid = i.indexrelid) as parent_valid,
              i.indisvalid as valid, t.relkind = 'p' as partitioned, i.indisclustered as clustered, format('%I.%I', tn.nspname, t.relname) as table_name,
              (select string_agg(a.attnum || '=' || a.attstattarget, ',' order by a.attnum) from pg_attribute a where a.attrelid = i.indexrelid and coalesce(a.attstattarget, -1) >= 0) as stattargets
            from pg_index i join pg_class c on c.oid = i.indexrelid join pg_namespace n on n.oid = c.relnamespace join pg_class t on t.oid = i.indrelid join pg_namespace tn on tn.oid = t.relnamespace
            where {ns} and {} and {} and {kept_t}",
            not_extension("pg_class", "c"),
            project_relation("t", "n")
        ))
        .await?;
    // A partitioned table's index that every partition's index is attached to is made on the table
    // itself, after those, which it attaches as it is made, keeping their names; one that some
    // partition has none for is made on the table alone (`on only`), and each partition's index is
    // attached to it after. A partition's index goes with its table's, and a partition made by the
    // plan takes its table's indexes with it.
    // A parent whose partition holds another index like the one attached to it is made on its
    // table alone, and that one attached by name: made on the table, it would attach either.
    // Postgres matches them without their names, storage options, sort order or nulls placement.
    static LOOSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r" WITH \([^)]*\)| DESC\b| ASC\b| NULLS (FIRST|LAST)\b").expect("a valid pattern"));
    let unnamed = |r: &Row| {
        let bare = super::last_written(r.text("name"));
        LOOSE.replace_all(&r.text("def").replacen(&format!(" INDEX {bare} ON "), " INDEX ON ", 1), "").into_owned()
    };
    let mut by_name_only: BTreeSet<String> = BTreeSet::new();
    for r in indexes.iter().filter(|r| r.get("parent").is_some()) {
        if indexes.iter().any(|o| o.text("rel") == r.text("rel") && o.text("oid") != r.text("oid") && unnamed(o) == unnamed(r)) {
            by_name_only.insert(r.text("parent").to_string());
        }
    }
    let valid = |index: &str| indexes.iter().find(|r| r.text("oid") == index).is_some_and(|r| r.flag("valid")) && !by_name_only.contains(index);
    // Each index after the one it is attached to, at any depth of partitions, which it names.
    let depth = |r: &Row| -> usize {
        let mut depth = 0;
        let mut at = r.get("parent").map(String::from);
        while let Some(parent) = at.filter(|_| depth < 64) {
            depth += 1;
            at = indexes.iter().find(|i| i.text("oid") == parent).and_then(|i| i.get("parent")).map(String::from);
        }
        depth
    };
    let mut ordered: Vec<&Row> = indexes.iter().collect();
    ordered.sort_by_key(|r| depth(r));
    {
        for r in ordered {
            let index = oid(r, "oid");
            let child = r.get("parent").is_some();
            if constraint_indexes.contains_key(&index) || (child && r.flag("keyed")) {
                continue;
            }
            let Some((table, _)) = relations.get(&oid(r, "rel")) else { continue };
            let id = format!("index {}", r.text("name"));
            ids.class.insert(index, id.clone());
            let def = r.text("def").to_string();

            // The index a table is clustered on, which goes and comes back with it.
            if r.flag("clustered") {
                let (t, bare) = (r.text("table_name"), super::last_written(r.text("name")));
                s.add(Object {
                    id: format!("cluster {table}"),
                    kind: Some(Kind::ColumnSetting),
                    owner: Some(id.clone()),
                    def: bare.clone(),
                    create: vec![format!("alter table {t} cluster on {bare}")],
                    drop: vec![format!("alter table {t} set without cluster")],
                    change: Change::Alter { blocks: false },
                    ..Object::default()
                });
            }
            // How closely the planner samples an expression column of it, where set.
            for target in r.text("stattargets").split(',').filter(|t| !t.is_empty()) {
                let Some((column, value)) = target.split_once('=') else { continue };
                let at = format!("alter index {} alter column {column} set statistics", r.text("name"));
                s.add(Object {
                    id: format!("statistics {id} column {column}"),
                    kind: Some(Kind::ColumnSetting),
                    owner: Some(id.clone()),
                    def: value.to_string(),
                    create: vec![format!("{at} {value}")],
                    drop: vec![format!("{at} -1")],
                    change: Change::Alter { blocks: false },
                    ..Object::default()
                });
            }
            // Changed by its alterer where it can be (attached or detached in place), else made again.
            let mut o = Object { id: id.clone(), kind: Some(Kind::Index), owner: Some(table.clone()), def: def.clone(), create: vec![def.clone()], drop: vec![format!("drop index {}", r.text("name"))], change: Change::Alter { blocks: false }, ..Object::default() };
            if r.flag("attached") {
                let made = if valid(r.text("oid")) { def.replacen(" ON ONLY ", " ON ", 1) } else { def.clone() };
                o.create = vec![made.clone()];
                o.extra.push(format!("rendering {made}"));
            }
            // A partitioned table's index is valid once every partition's is attached to it: one the
            // target has valid where this one isn't is made again, attaching them as it is made.
            if r.flag("partitioned") && !r.flag("valid") {
                o.def.push_str(PARTITIONED_INVALID);
                // A partition made under it takes a copy of it, which the target may not have: it
                // is made again over its table's partitions, after them.
                let mut over: Vec<String> = rels.iter().filter(|p| p.get("bound").is_some() && p.get("parent") == Some(r.text("table_name"))).map(|p| format!("table {}", p.text("name"))).collect();
                over.sort();
                o.def.push_str(&format!("\nover {}", over.join(", ")));
                o.after.extend(over);
            }
            if let Some(parent) = r.get("parent").and_then(|p| p.parse::<u32>().ok()).and_then(|p| ids.class.get(&p).cloned()) {
                let parent_name = parent.split_once(' ').map(|(_, n)| n.to_string()).unwrap_or_default();
                o.def = format!("{def}\nattached to {parent_name}");
                o.extra.push(format!("attached to {parent_name}"));
                o.goes_with = Some(parent.clone());
                o.inline = true;
                o.change = Change::Alter { blocks: false };
                if valid(r.text("parent")) {
                    if let Some(p) = s.objects.get_mut(&parent) {
                        p.after.insert(id.clone());
                    }
                } else {
                    // Made, where its table is attached as the plan's, by that attach already.
                    o.create = vec![if_not_exists(&def)];
                    o.create.push(format!("alter index {parent_name} attach partition {}", r.text("name")));
                    o.deps.insert(parent);
                    o.extra.push("attached by statement".into());
                }
            }
            // The table's indexes, and of those the ones under its parent's, which a table attached
            // as a partition is to have before the attach (`made_before_attach`).
            if let Some(t) = s.objects.get_mut(table) {
                t.extra.push(format!("{TABLE_INDEX}{id}"));
                if child {
                    let by_statement = o.extra.iter().any(|l| l == "attached by statement");
                    t.extra.push(format!("{ATTACHED_INDEX}{id}{SEP}{def}{SEP}{by_statement}"));
                }
            }
            s.add(o);
        }
    }

    // A table's replica identity where it isn't the default (its primary key): what logical
    // replication sends of a changed row, which Supabase Realtime needs `full` for. One that names
    // an index is made after it.
    for r in &rels {
        let Some(how) = r.get("replica") else { continue };
        let name = r.text("name");
        let deps = r.get("replica_index").and_then(|i| i.parse::<u32>().ok()).and_then(|i| ids.class.get(&i).cloned()).into_iter().collect();
        s.add(Object {
            id: format!("replica identity {name}"),
            kind: Some(Kind::Rls),
            owner: Some(relations[&oid(r, "oid")].0.clone()),
            def: how.to_string(),
            create: vec![format!("alter table {name} replica identity {how}")],
            drop: vec![format!("alter table {name} replica identity default")],
            deps,
            change: Change::Alter { blocks: false },
            ..Object::default()
        });
    }

    for r in db
        .rows(&format!(
            "select p.oid, p.prokind as kind, {} as acl, format('%s', p.oid::regprocedure) as ident, format('%I.%I', n.nspname, p.proname) as qname, pg_get_function_result(p.oid) as result, pg_get_function_arguments(p.oid) as args,
              case when p.prokind <> 'a' then pg_get_functiondef(p.oid) end as def,
              case when p.prokind = 'a' then ({}) end as agg
            from pg_proc p join pg_namespace n on n.oid = p.pronamespace
            where p.prokind in ('f', 'p', 'w', 'a') and {ns} and {} and {} and not {}",
            acl_in("p.proacl", 'f', "p.proowner", Some("p.pronamespace")),
            crate::catalog::aggregate_options("p"),
            not_extension("pg_proc", "p"),
            not_platform("p.proowner"),
            made_with("pg_proc", "p")
        ))
        .await?
    {
        let ident = r.text("ident").to_string();
        let id = format!("function {ident}");
        ids.procs.insert(oid(&r, "oid"), id.clone());
        let word = match r.text("kind") {
            "p" => "procedure",
            "a" => "aggregate",
            _ => "function",
        };
        // An aggregate of no arguments is written `(*)` wherever it is named.
        let star = |text: &str| if word == "aggregate" && text.ends_with("()") { format!("{}(*)", &text[..text.len() - 2]) } else { text.to_string() };
        let (def, create) = if word == "aggregate" {
            let def = format!("aggregate ({})", r.text("agg"));
            let args = if r.text("args").is_empty() { "*" } else { r.text("args") };
            (def, format!("create aggregate {}({args}) ({})", r.text("qname"), r.text("agg")))
        } else {
            let text = r.text("def").trim().to_string();
            (text.clone(), text)
        };
        s.add(Object {
            id,
            kind: Some(Kind::Function),
            // Replaced in place (create or replace) when its result and arguments stay; the
            // alterer decides.
            // Its kind with them: create or replace can't make a function a window function, or back.
            def: format!("{def}\n-- result {}; arguments {}; kind {}", r.text("result"), r.text("args"), r.text("kind")),
            create: vec![create],
            drop: vec![format!("drop {word} {}", star(&ident))],
            change: Change::Alter { blocks: false },
            ..Object::default()
        });
        grants(&mut s, r.text("acl"), &ident, &format!("function {ident}"), if word == "procedure" { "procedure" } else { "function" });
    }

    // Base types: a shell first, then the functions that read and write it, which name it, then
    // the type itself over them. They are one object, made and dropped together: the type cannot
    // be dropped while its functions stand, nor they while it does, so it is dropped with cascade,
    // after everything else that uses it.
    for r in db
        .rows(&format!(
            "select t.oid, format('%I.%I', n.nspname, t.typname) as name, t.typinput::oid as input, t.typoutput::oid as output, t.typreceive::oid as receive, t.typsend::oid as send,
              concat_ws(', ', 'input = ' || format('%s', t.typinput::regproc), 'output = ' || format('%s', t.typoutput::regproc),
                case when t.typreceive <> 0 then 'receive = ' || format('%s', t.typreceive::regproc) end,
                case when t.typsend <> 0 then 'send = ' || format('%s', t.typsend::regproc) end,
                case when t.typmodin <> 0 then 'typmod_in = ' || format('%s', t.typmodin::regproc) end,
                case when t.typmodout <> 0 then 'typmod_out = ' || format('%s', t.typmodout::regproc) end,
                case when t.typanalyze <> 0 then 'analyze = ' || format('%s', t.typanalyze::regproc) end,
                case when t.typsubscript <> 0 then 'subscript = ' || format('%s', t.typsubscript::regproc) end,
                'internallength = ' || case when t.typlen < 0 then 'variable' else t.typlen::text end,
                case when t.typbyval then 'passedbyvalue' end,
                'alignment = ' || case t.typalign when 'c' then 'char' when 's' then 'int2' when 'i' then 'int4' else 'double' end,
                'storage = ' || case t.typstorage when 'p' then 'plain' when 'e' then 'external' when 'm' then 'main' else 'extended' end,
                case when t.typcategory <> 'U' then 'category = ' || quote_literal(t.typcategory::text) end,
                case when t.typispreferred then 'preferred = true' end,
                case when t.typdefault is not null then 'default = ' || quote_literal(t.typdefault) end,
                case when t.typelem <> 0 then 'element = ' || format_type(t.typelem, null) end,
                case when t.typdelim <> ',' then 'delimiter = ' || quote_literal(t.typdelim::text) end,
                case when t.typcollation <> 0 then 'collatable = true' end) as def
            from pg_type t join pg_namespace n on n.oid = t.typnamespace
            where t.typtype = 'b' and {ns} and {} and {} and not exists (select 1 from pg_type e where e.typarray = t.oid)",
            not_extension("pg_type", "t"),
            not_platform("t.typowner")
        ))
        .await?
    {
        let name = r.text("name");
        let id = format!("type {name}");
        ids.types.insert(oid(&r, "oid"), id.clone());
        let mut create = vec![format!("create type {name}")];
        let mut def = r.text("def").to_string();
        for f in ["input", "output", "receive", "send"] {
            let Some(function) = ids.procs.get(&oid(&r, f)).cloned() else { continue };
            if let Some(o) = s.objects.remove(&function) {
                create.extend(o.create);
                def.push_str(&format!("\n{}", o.def));
                s.objects.retain(|_, g| g.owner.as_deref() != Some(function.as_str()));
            }
            ids.procs.insert(oid(&r, f), id.clone());
        }
        create.push(format!("create type {name} ({})", r.text("def")));
        s.add(Object { id, kind: Some(Kind::Type), def, create, drop: vec![format!("drop type {name} cascade")], ..Object::default() });
    }
    // A shell type, made to be defined later: a base type's definition makes it first itself.
    for r in db
        .rows(&format!(
            "select t.oid, format('%I.%I', n.nspname, t.typname) as name from pg_type t join pg_namespace n on n.oid = t.typnamespace
            where t.typtype = 'p' and not t.typisdefined and {ns} and {} and {}",
            not_extension("pg_type", "t"),
            not_platform("t.typowner")
        ))
        .await?
    {
        let name = r.text("name");
        let id = format!("type {name}");
        ids.types.insert(oid(&r, "oid"), id.clone());
        s.add(Object { id, kind: Some(Kind::Type), def: "shell".into(), create: vec![format!("create type {name}")], drop: vec![format!("drop type {name}")], ..Object::default() });
    }

    for r in db
        .rows(&format!(
            "select tg.oid, format('%I', tg.tgname) as name, format('%I.%I', n.nspname, c.relname) as rel, c.oid as reloid, pg_get_triggerdef(tg.oid, false) as def, tg.tgenabled as enabled
            from pg_trigger tg join pg_class c on c.oid = tg.tgrelid join pg_namespace n on n.oid = c.relnamespace join pg_proc f on f.oid = tg.tgfoid
            where not tg.tgisinternal and tg.tgparentid = 0 and {ns} and {} and {} and {trigger_function} and {kept_rel} and not {}",
            not_extension("pg_class", "c"),
            not_platform("f.proowner"),
            crate::catalog::pg_tool_trigger("tg")
        ))
        .await?
    {
        // A trigger of the project's on a platform's table (Supabase's `auth.users`) is the
        // project's, with no table of the project's to go with.
        let table = relations.get(&oid(&r, "reloid")).map(|(t, _)| t.clone());
        let (rel, name) = (r.text("rel"), r.text("name"));
        let id = format!("trigger {rel}.{name}");
        ids.triggers.insert(oid(&r, "oid"), id.clone());
        let enabled = match r.text("enabled") {
            "D" => Some(format!("alter table {rel} disable trigger {name}")),
            "R" => Some(format!("alter table {rel} enable replica trigger {name}")),
            "A" => Some(format!("alter table {rel} enable always trigger {name}")),
            _ => None,
        };
        s.add(Object {
            id,
            kind: Some(Kind::Trigger),
            owner: table,
            def: format!("{} {}", r.text("def"), r.text("enabled")),
            create: [Some(r.text("def").to_string()), enabled].into_iter().flatten().collect(),
            drop: vec![format!("drop trigger {name} on {rel}")],
            change: if db.is_dsql() { Change::Alter { blocks: false } } else { Change::default() },
            ..Object::default()
        });
    }
    // A trigger a partitioned table's makes on a partition, fired otherwise there (disabled, or for
    // replicas): set on the partition once the parent's trigger is made, which makes it.
    for r in db
        .rows(&format!(
            "select format('%I', tg.tgname) as name, format('%I.%I', n.nspname, c.relname) as rel, c.oid as reloid, tg.tgenabled as enabled, tg.tgparentid as parent,
              (select p.tgenabled from pg_trigger p where p.oid = tg.tgparentid) as parent_enabled
            from pg_trigger tg join pg_class c on c.oid = tg.tgrelid join pg_namespace n on n.oid = c.relnamespace
            where tg.tgparentid <> 0 and tg.tgenabled <> (select p.tgenabled from pg_trigger p where p.oid = tg.tgparentid) and {ns} and {} and {kept_rel} and not {}",
            not_extension("pg_class", "c"),
            crate::catalog::pg_tool_trigger("tg")
        ))
        .await?
    {
        let (rel, name) = (r.text("rel"), r.text("name"));
        let Some(parent) = ids.triggers.get(&oid(&r, "parent")).cloned() else { continue };
        let set = |mode: &str| match mode {
            "D" => "disable trigger",
            "R" => "enable replica trigger",
            "A" => "enable always trigger",
            _ => "enable trigger",
        };
        // Taken off, it fires as its parent's does.
        let (set, back) = (set(r.text("enabled")), set(r.text("parent_enabled")));
        s.add(Object {
            id: format!("fired trigger {rel}.{name}"),
            kind: Some(Kind::Trigger),
            owner: relations.get(&oid(&r, "reloid")).map(|(t, _)| t.clone()),
            def: r.text("enabled").to_string(),
            create: vec![format!("alter table {rel} {set} {name}")],
            drop: vec![format!("alter table {rel} {back} {name}")],
            deps: [parent].into_iter().collect(),
            change: Change::Alter { blocks: false },
            ..Object::default()
        });
    }

    for r in db
        .rows(&format!(
            "select p.oid, format('%I', p.polname) as name, format('%I.%I', n.nspname, c.relname) as rel, c.oid as reloid, p.polcmd as cmd, p.polpermissive as permissive,
              (select string_agg(case when r = 0 then 'public' else quote_ident(pg_get_userbyid(r)) end, ', ' order by 1) from unnest(p.polroles) r) as roles,
              pg_get_expr(p.polqual, p.polrelid) as qual, pg_get_expr(p.polwithcheck, p.polrelid) as check
            from pg_policy p join pg_class c on c.oid = p.polrelid join pg_namespace n on n.oid = c.relnamespace where {ns} and {kept_rel}",
        ))
        .await?
    {
        let (rel, name) = (r.text("rel"), r.text("name"));
        let id = format!("policy {rel}.{name}");
        ids.policies.insert(oid(&r, "oid"), id.clone());
        let table = relations.get(&oid(&r, "reloid")).map(|(t, _)| t.clone());
        let cmd = match r.text("cmd") {
            "r" => "select",
            "a" => "insert",
            "w" => "update",
            "d" => "delete",
            _ => "all",
        };
        let def = format!(
            "as {} for {cmd} to {}{}{}",
            if r.flag("permissive") { "permissive" } else { "restrictive" },
            r.text("roles"),
            r.get("qual").map(|q| format!(" using ({q})")).unwrap_or_default(),
            r.get("check").map(|c| format!(" with check ({c})")).unwrap_or_default()
        );
        s.add(Object {
            id,
            kind: Some(Kind::Policy),
            owner: table,
            create: vec![format!("create policy {name} on {rel} {def}")],
            drop: vec![format!("drop policy {name} on {rel}")],
            def,
            ..Object::default()
        });
    }

    for r in db
        .rows(&format!(
            "select r.oid, r.ev_class, format('%I', r.rulename) as name, format('%I.%I', n.nspname, c.relname) as rel, pg_get_ruledef(r.oid, false) as def, r.rulename = '_RETURN' as view, r.ev_enabled as enabled
            from pg_rewrite r join pg_class c on c.oid = r.ev_class join pg_namespace n on n.oid = c.relnamespace where {ns} and {} and {kept_rel}",
            project_relation("c", "n")
        ))
        .await?
    {
        let Some((owner, _)) = relations.get(&oid(&r, "ev_class")) else { continue };
        if r.flag("view") {
            ids.rewrites.insert(oid(&r, "oid"), owner.clone());
            continue;
        }
        let id = format!("rule {}.{}", r.text("rel"), r.text("name"));
        ids.rewrites.insert(oid(&r, "oid"), id.clone());
        // Fired in origin and local sessions (O), never (D), in replicas (R), or always (A).
        let enabled = match r.text("enabled") {
            "D" => Some(format!("alter table {} disable rule {}", r.text("rel"), r.text("name"))),
            "R" => Some(format!("alter table {} enable replica rule {}", r.text("rel"), r.text("name"))),
            "A" => Some(format!("alter table {} enable always rule {}", r.text("rel"), r.text("name"))),
            _ => None,
        };
        s.add(Object {
            id,
            kind: Some(Kind::Rule),
            owner: Some(owner.clone()),
            def: format!("{} {}", r.text("def"), r.text("enabled")),
            create: [Some(r.text("def").trim_end_matches(';').to_string()), enabled].into_iter().flatten().collect(),
            change: Change::Alter { blocks: false },
            drop: vec![format!("drop rule {} on {}", r.text("name"), r.text("rel"))],
            ..Object::default()
        });
    }

    for r in db
        .rows(&format!(
            "select s.oid, format('%I.%I', n.nspname, s.stxname) as name, pg_get_statisticsobjdef(s.oid) as def, s.stxrelid as rel,
              nullif(coalesce(s.stxstattarget::int, -1), -1) as target
            from pg_statistic_ext s join pg_namespace n on n.oid = s.stxnamespace where {ns} and {} and {}",
            crate::catalog::on_a_kept_table("s"),
            format!("({} or {})", not_platform("s.stxowner"), not_platform_schema("n"))
        ))
        .await?
    {
        let id = format!("statistics {}", r.text("name"));
        ids.statistics.insert(oid(&r, "oid"), id.clone());
        s.add(Object {
            id,
            kind: Some(Kind::Statistics),
            owner: relations.get(&oid(&r, "rel")).map(|(t, _)| t.clone()),
            // Its columns as a set, which the server writes in the table's order of them.
            def: crate::catalog::statistics_def(r.text("def")),
            create: vec![r.text("def").to_string()],
            drop: vec![format!("drop statistics {}", r.text("name"))],
            ..Object::default()
        });
        // Its own statistics target, which its definition doesn't print.
        if let Some(target) = r.get("target") {
            let id = format!("statistics {}", r.text("name"));
            s.add(Object {
                id: format!("target {id}"),
                kind: Some(Kind::ColumnSetting),
                owner: Some(id.clone()),
                def: target.to_string(),
                create: vec![format!("alter statistics {} set statistics {target}", r.text("name"))],
                drop: vec![format!("alter statistics {} set statistics -1", r.text("name"))],
                deps: [id].into_iter().collect(),
                change: Change::Alter { blocks: false },
                ..Object::default()
            });
        }
    }

    for r in db
        .rows(&format!(
            "select o.oid, format('%s', o.oid::regoperator) as ident, format('%I.%s', n.nspname, o.oprname) as name, o.oprleft, o.oprright,
              case when o.oprleft <> 0 then format_type(o.oprleft, null) end as lt, case when o.oprright <> 0 then format_type(o.oprright, null) end as rt,
              format('%s', o.oprcode::regprocedure) as func, format('%s', o.oprcode::regproc) as proc,
              case when o.oprcom <> 0 then 'operator(' || (select format('%I.%s', cn.nspname, c.oprname) from pg_operator c join pg_namespace cn on cn.oid = c.oprnamespace where c.oid = o.oprcom) || ')' end as com,
              case when o.oprnegate <> 0 then 'operator(' || (select format('%I.%s', cn.nspname, c.oprname) from pg_operator c join pg_namespace cn on cn.oid = c.oprnamespace where c.oid = o.oprnegate) || ')' end as neg,
              case when o.oprrest <> 0 then format('%s', o.oprrest::regproc) end as rest, case when o.oprjoin <> 0 then format('%s', o.oprjoin::regproc) end as join, o.oprcanhash as hashes, o.oprcanmerge as merges
            from pg_operator o join pg_namespace n on n.oid = o.oprnamespace where {ns} and {} and {}",
            not_extension("pg_operator", "o"),
            not_platform("o.oprowner")
        ))
        .await?
    {
        let ident = r.text("ident");
        let id = format!("operator {ident}");
        ids.operators.insert(oid(&r, "oid"), id.clone());
        let drop_args = format!("({}, {})", r.get("lt").unwrap_or("none"), r.get("rt").unwrap_or("none"));
        // An expression index's statistics, which the server's rebuild of the index around a change
        // of its column loses: on the index's columns, to be set again.
        // A shell operator, which an operator naming it as its commutator or negator made: made
        // again by that operator, and dropped on its own.
        if r.text("proc") == "-" {
            s.add(Object { id, kind: Some(Kind::Operator), def: "shell".into(), drop: vec![format!("drop operator {}{drop_args}", r.text("name"))], ..Object::default() });
            continue;
        }
        let mut options = vec![format!("function = {}", r.text("proc"))];
        if let Some(lt) = r.get("lt") {
            options.push(format!("leftarg = {lt}"));
        }
        if let Some(rt) = r.get("rt") {
            options.push(format!("rightarg = {rt}"));
        }
        for (key, column) in [("commutator", "com"), ("negator", "neg"), ("restrict", "rest"), ("join", "join")] {
            if let Some(v) = r.get(column) {
                options.push(format!("{key} = {v}"));
            }
        }
        if r.flag("hashes") {
            options.push("hashes".into());
        }
        if r.flag("merges") {
            options.push("merges".into());
        }
        let def = options.join(", ");
        s.add(Object { id, kind: Some(Kind::Operator), create: vec![format!("create operator {} ({def})", r.text("name"))], drop: vec![format!("drop operator {}{drop_args}", r.text("name"))], def, ..Object::default() });
    }

    // Operator families and classes: a family first, then each class in it with the members
    // bound to the class, then the family's loose members.
    let member = |r: &Row| -> String {
        if r.text("what") == "operator" {
            format!("operator {} {}({}, {}){}", r.text("num"), r.text("name"), r.text("lt"), r.text("rt"), r.get("sort").map(|s| format!(" for order by {s}")).unwrap_or_else(|| " for search".into()))
        } else {
            format!("function {} ({}, {}) {}", r.text("num"), r.text("lt"), r.text("rt"), r.text("name"))
        }
    };
    let members = db
        .rows(
            "select 'operator' as what, ao.amopfamily as family, ao.amopstrategy as num, format_type(ao.amoplefttype, null) as lt, format_type(ao.amoprighttype, null) as rt,
               format('%I.%s', n.nspname, o.oprname) as name, case when ao.amoppurpose = 'o' then (select format('%I.%I', fn.nspname, f.opfname) from pg_opfamily f join pg_namespace fn on fn.oid = f.opfnamespace where f.oid = ao.amopsortfamily) end as sort,
               (select d.refobjid from pg_depend d where d.classid = 'pg_amop'::regclass and d.objid = ao.oid and d.refclassid = 'pg_opclass'::regclass) as class, ao.amopopr as ref, 'pg_operator' as refcls
             from pg_amop ao join pg_operator o on o.oid = ao.amopopr join pg_namespace n on n.oid = o.oprnamespace where ao.amopfamily >= 16384
             union all
             select 'function', ap.amprocfamily, ap.amprocnum, format_type(ap.amproclefttype, null), format_type(ap.amprocrighttype, null), format('%s', ap.amproc::regprocedure), null,
               (select d.refobjid from pg_depend d where d.classid = 'pg_amproc'::regclass and d.objid = ap.oid and d.refclassid = 'pg_opclass'::regclass), ap.amproc, 'pg_proc'
             from pg_amproc ap where ap.amprocfamily >= 16384 order by 2, 1 desc, 3",
        )
        .await?;
    for r in db
        .rows(&format!(
            "select f.oid, format('%I.%I', n.nspname, f.opfname) as name, am.amname as am from pg_opfamily f join pg_namespace n on n.oid = f.opfnamespace join pg_am am on am.oid = f.opfmethod
            where {ns} and {} and {}",
            not_extension("pg_opfamily", "f"),
            not_platform("f.opfowner")
        ))
        .await?
    {
        let (name, am) = (r.text("name"), r.text("am"));
        let id = format!("operator family {name} using {am}");
        ids.opfamilies.insert(oid(&r, "oid"), id.clone());
        let loose: Vec<String> = members.iter().filter(|m| m.text("family") == r.text("oid") && m.get("class").is_none()).map(member).collect();
        let mut create = vec![format!("create operator family {name} using {am}")];
        if !loose.is_empty() {
            create.push(format!("alter operator family {name} using {am} add\n  {}", loose.join(",\n  ")));
        }
        s.add(Object { id, kind: Some(Kind::Operator), def: loose.join(", "), create, drop: vec![format!("drop operator family {name} using {am}")], ..Object::default() });
    }
    for r in db
        .rows(&format!(
            "select c.oid, format('%I.%I', n.nspname, c.opcname) as name, am.amname as am, c.opcdefault as is_default, format_type(c.opcintype, null) as type, c.opcfamily as family,
              case when c.opckeytype <> 0 then format_type(c.opckeytype, null) end as storage
            from pg_opclass c join pg_namespace n on n.oid = c.opcnamespace join pg_am am on am.oid = c.opcmethod where {ns} and {} and {}",
            not_extension("pg_opclass", "c"),
            not_platform("c.opcowner")
        ))
        .await?
    {
        let (name, am) = (r.text("name"), r.text("am"));
        let id = format!("operator class {name} using {am}");
        ids.opclasses.insert(oid(&r, "oid"), id.clone());
        let mine: Vec<&Row> = members.iter().filter(|m| m.get("class") == r.get("oid")).collect();
        let mut items: Vec<String> = mine.iter().map(|m| member(m)).collect();
        if let Some(storage) = r.get("storage") {
            items.push(format!("storage {storage}"));
        }
        let family = ids.opfamilies.get(&oid(&r, "family")).cloned();
        let family_clause = family.as_deref().and_then(|f| f.strip_prefix("operator family ")).and_then(|f| f.rsplit_once(" using ")).map(|(f, _)| format!(" family {f}")).unwrap_or_default();
        let def = format!("{}for type {} using {am}{family_clause} as {}", if r.flag("is_default") { "default " } else { "" }, r.text("type"), items.join(", "));
        let mut deps: BTreeSet<String> = family.into_iter().collect();
        for m in &mine {
            if let Some(d) = ids.of(m.text("refcls"), oid(m, "ref"), 0) {
                deps.insert(d);
            }
        }
        s.add(Object {
            id,
            kind: Some(Kind::Operator),
            create: vec![format!("create operator class {name} {}", def.replacen(" as ", " as\n  ", 1).replace(", operator ", ",\n  operator ").replace(", function ", ",\n  function "))],
            drop: vec![format!("drop operator class {name} using {am}")],
            def,
            deps,
            ..Object::default()
        });
    }

    let user_casts = crate::catalog::user_cast(db.is_dsql(), "c");
    for r in db
        .rows(&format!(
            "select c.oid, c.castsource, format_type(c.castsource, null) as src, format_type(c.casttarget, null) as tgt, case when c.castfunc <> 0 then format('%s', c.castfunc::regprocedure) end as func,
              c.castcontext as context, c.castmethod as method
            from pg_cast c where {} and {} and not {} and {}",
            user_casts,
            not_extension("pg_cast", "c"),
            made_with("pg_cast", "c"),
            if platform.is_some() { "false" } else { "true" }
        ))
        .await?
    {
        let head = format!("({} as {})", r.text("src"), r.text("tgt"));
        let id = format!("cast {head}");
        ids.casts.insert(oid(&r, "oid"), id.clone());
        cast_sources.push((id.clone(), oid(&r, "castsource")));
        let how = match (r.text("method"), r.get("func")) {
            ("f", Some(f)) => format!("with function {f}"),
            ("i", _) => "with inout".to_string(),
            _ => "without function".to_string(),
        };
        let context = match r.text("context") {
            "a" => " as assignment",
            "i" => " as implicit",
            _ => "",
        };
        let def = format!("{how}{context}");
        s.add(Object { id, kind: Some(Kind::Cast), create: vec![format!("create cast {head} {def}")], drop: vec![format!("drop cast {head}")], def, ..Object::default() });
    }

    // Foreign-data wrappers: what a server of theirs connects with.
    for r in db
        .rows(&format!(
            "select w.oid, format('%I', w.fdwname) as name, case when w.fdwhandler <> 0 then format('%s', w.fdwhandler::regproc) end as handler,
              case when w.fdwvalidator <> 0 then format('%s', w.fdwvalidator::regproc) end as validator, {} as options, {} as acl
            from pg_foreign_data_wrapper w where {} and {}",
            option_pairs("w.fdwoptions"),
            acl("w.fdwacl", 'F', "w.fdwowner"),
            crate::catalog::not_extension("pg_foreign_data_wrapper", "w"),
            database_wide("w.fdwowner")
        ))
        .await?
    {
        let name = r.text("name");
        let id = format!("foreign data wrapper {name}");
        ids.wrappers.insert(oid(&r, "oid"), id.clone());
        let options: Vec<(String, String)> = serde_json::from_str(r.text("options")).unwrap_or_default();
        let def = format!(
            "{}{}{}",
            r.get("handler").map(|h| format!(" handler {h}")).unwrap_or_default(),
            r.get("validator").map(|v| format!(" validator {v}")).unwrap_or_default(),
            options_clause(&options)
        );
        let extra = vec![format!("handler {}", r.get("handler").unwrap_or("")), format!("validator {}", r.get("validator").unwrap_or("")), format!("options {}", r.text("options"))];
        grants(&mut s, r.text("acl"), name, &id, "foreign data wrapper");
        s.add(Object {
            id,
            kind: Some(Kind::Server),
            create: vec![format!("create foreign data wrapper {name}{def}")],
            drop: vec![format!("drop foreign data wrapper {name}")],
            def,
            extra,
            change: Change::Alter { blocks: false },
            ..Object::default()
        });
    }

    for r in db
        .rows(&format!(
            "select s.oid, format('%I', s.srvname) as name, format('%I', w.fdwname) as fdw, s.srvtype as type, s.srvversion as version,
              (select string_agg(format('%I %L', split_part(o, '=', 1), substr(o, strpos(o, '=') + 1)), ', ') from unnest(s.srvoptions) o) as options, {} as acl
            from pg_foreign_server s join pg_foreign_data_wrapper w on w.oid = s.srvfdw where {}",
            acl("s.srvacl", 'S', "s.srvowner"),
            database_wide("s.srvowner")
        ))
        .await?
    {
        let name = r.text("name");
        let id = format!("server {name}");
        ids.servers.insert(oid(&r, "oid"), id.clone());
        let def = format!(
            "{}{}foreign data wrapper {}{}",
            r.get("type").map(|t| format!("type {} ", literal(t))).unwrap_or_default(),
            r.get("version").map(|v| format!("version {} ", literal(v))).unwrap_or_default(),
            r.text("fdw"),
            r.get("options").map(|o| format!(" options ({o})")).unwrap_or_default()
        );
        grants(&mut s, r.text("acl"), name, &id, "foreign server");
        s.add(Object { id, kind: Some(Kind::Server), create: vec![format!("create server {name} {def}")], drop: vec![format!("drop server {name}")], def, ..Object::default() });
    }

    // Event triggers: a function run on DDL, as a whole database's.
    for r in db
        .rows(&format!(
            "select et.oid, format('%I', et.evtname) as name, et.evtevent as event, format('%s', et.evtfoid::regproc) as function, et.evtenabled as enabled,
              (select string_agg(quote_literal(t), ', ' order by t) from unnest(et.evttags) t) as tags
            from pg_event_trigger et where {} and {}",
            crate::catalog::not_extension("pg_event_trigger", "et"),
            database_wide("et.evtowner")
        ))
        .await?
    {
        let name = r.text("name");
        let id = format!("event trigger {name}");
        ids.event_triggers.insert(oid(&r, "oid"), id.clone());
        let when = r.get("tags").map(|t| format!(" when tag in ({t})")).unwrap_or_default();
        let enabled = match r.text("enabled") {
            "D" => Some(format!("alter event trigger {name} disable")),
            "R" => Some(format!("alter event trigger {name} enable replica")),
            "A" => Some(format!("alter event trigger {name} enable always")),
            _ => None,
        };
        s.add(Object {
            id,
            kind: Some(Kind::Trigger),
            def: format!("on {}{when} execute function {}() {}", r.text("event"), r.text("function"), r.text("enabled")),
            create: [Some(format!("create event trigger {name} on {}{when} execute function {}()", r.text("event"), r.text("function"))), enabled].into_iter().flatten().collect(),
            drop: vec![format!("drop event trigger {name}")],
            extra: vec![format!("enabled {}", r.text("enabled"))],
            change: Change::Alter { blocks: false },
            ..Object::default()
        });
    }

    // Publications: what each publishes, from the tables and schemas it names.
    // Postgres 15 publishes some of a table's columns, its rows that match a filter, and schemas.
    // The columns a table's list names, by name, which a publication depends on.
    let (columns, schemas, listed) = if version >= 150000 {
        (
            "coalesce(' (' || (select string_agg(format('%I', a.attname), ', ' order by a.attnum) from pg_attribute a where a.attrelid = c.oid and a.attnum = any(pr.prattrs::int2[])) || ')', '') || coalesce(' where (' || pg_get_expr(pr.prqual, c.oid) || ')', '')",
            "(select json_agg(format('%I', n.nspname) order by n.nspname) from pg_publication_namespace pn join pg_namespace n on n.oid = pn.pnnspid where pn.pnpubid = p.oid)",
            "coalesce((select json_agg(format('%I', a.attname)) from pg_attribute a where a.attrelid = c.oid and a.attnum = any(pr.prattrs::int2[])), '[]'::json)",
        )
    } else {
        ("''", "null::json", "'[]'::json")
    };
    // Another tool's schemas and tables are in no publication's list, and another tool's publication is read as none.
    let schemas = schemas.replace("where pn.pnpubid = p.oid)", &format!("where pn.pnpubid = p.oid and {})", crate::catalog::user_ns()));
    let (published, tool_publication) = (crate::catalog::pg_published("c", "n"), crate::catalog::pg_tool_publication("p"));
    // Postgres 18 publishes a table's stored generated columns where a publication says so.
    let generated = if version >= 180000 { "p.pubgencols = 's'" } else { "false" };
    // Postgres 19 publishes all sequences, and all tables but those an EXCEPT names, which it keeps among the publication's tables, marked.
    let (all_sequences, listed_only, excepted) = if version >= 190000 {
        ("p.puballsequences", "and not pr.prexcept", "format('%s', (select json_agg(format('%I.%I', n.nspname, c.relname) order by format('%I.%I', n.nspname, c.relname)) from pg_publication_rel pr join pg_class c on c.oid = pr.prrelid join pg_namespace n on n.oid = c.relnamespace where pr.prpubid = p.oid and pr.prexcept))")
    } else {
        ("false", "", "'null'")
    };
    // The tables of another tool's an EXCEPT of the live publication names, which a change to what it
    // covers names again.
    let unlisted_except = if version >= 190000 {
        format!("format('%s', (select json_agg(format('%I.%I', n.nspname, c.relname)) from pg_publication_rel pr join pg_class c on c.oid = pr.prrelid join pg_namespace n on n.oid = c.relnamespace where pr.prpubid = p.oid and pr.prexcept and not {published}))")
    } else {
        "'null'".to_string()
    };
    let excepted = excepted.replace("and pr.prexcept))", &format!("and pr.prexcept and {published}))"));
    for r in db
        .rows(&format!(
            "select p.oid, format('%I', p.pubname) as name, p.puballtables as all_tables, {all_sequences} as all_sequences, {excepted} as excepted, p.pubviaroot as via_root, {generated} as generated,
              concat_ws(', ', case when p.pubinsert then 'insert' end, case when p.pubupdate then 'update' end, case when p.pubdelete then 'delete' end, case when p.pubtruncate then 'truncate' end) as publish,
              format('%s', (select json_agg(json_build_array(format('%I.%I', n.nspname, c.relname), format('%I.%I', n.nspname, c.relname) || {columns}, {listed}) order by format('%I.%I', n.nspname, c.relname)) from pg_publication_rel pr join pg_class c on c.oid = pr.prrelid join pg_namespace n on n.oid = c.relnamespace where pr.prpubid = p.oid {listed_only} and {published})) as tables,
              format('%s', {schemas}) as schemas,
              {unlisted_except} as unlisted_except
            from pg_publication p where {} and not {tool_publication}",
            database_wide("p.pubowner")
        ))
        .await?
    {
        let name = r.text("name");
        let tables: Vec<(String, String, Vec<String>)> = serde_json::from_str(r.text("tables")).unwrap_or_default();
        let in_schemas: Vec<String> = serde_json::from_str(r.text("schemas")).unwrap_or_default();
        let excepted: Vec<String> = serde_json::from_str(r.text("excepted")).unwrap_or_default();
        let mut what = Vec::new();
        if r.flag("all_tables") {
            what.push(if excepted.is_empty() { "all tables".to_string() } else { format!("all tables except (table {})", excepted.iter().map(|t| format!("only {t}")).collect::<Vec<_>>().join(", ")) });
        }
        if r.flag("all_sequences") {
            what.push("all sequences".to_string());
        }
        let all = what.join(", ");
        // Each table it holds as itself alone: Postgres lists a table's inheriting children as tables
        // of their own where a publication takes them, so a table named without `only` would bring
        // children the target leaves out.
        if !tables.is_empty() {
            what.push(format!("table {}", tables.iter().map(|(_, t, _)| format!("only {t}")).collect::<Vec<_>>().join(", ")));
        }
        if !in_schemas.is_empty() {
            what.push(format!("tables in schema {}", in_schemas.join(", ")));
        }
        let mut with = Vec::new();
        if r.text("publish") != "insert, update, delete, truncate" {
            with.push(format!("publish = {}", literal(r.text("publish"))));
        }
        if r.flag("via_root") {
            with.push("publish_via_partition_root = true".into());
        }
        if r.flag("generated") {
            with.push("publish_generated_columns = stored".into());
        }
        let def = format!(
            "{}{}",
            if what.is_empty() { String::new() } else { format!(" for {}", what.join(", ")) },
            if with.is_empty() { String::new() } else { format!(" with ({})", with.join(", ")) }
        );
        let deps = tables
            .iter()
            .flat_map(|(t, _, listed)| std::iter::once(format!("table {t}")).chain(listed.iter().map(move |c| format!("column {t}.{c}"))))
            .chain(in_schemas.iter().map(|n| format!("schema {n}")))
            .chain(excepted.iter().map(|t| format!("table {t}")))
            .collect();
        let mut objects: Vec<String> = tables.iter().map(|(_, t, _)| format!("table only {t}")).collect();
        objects.extend(in_schemas.iter().map(|n| format!("tables in schema {n}")));
        let mut extra = vec![format!("all {all}"), format!("objects {}", objects.join(", ")), format!("with {}", with.join(", ")), format!("publish {}", r.text("publish"))];
        let unlisted_except: Vec<String> = serde_json::from_str(r.text("unlisted_except")).unwrap_or_default();
        if !unlisted_except.is_empty() {
            extra.push(format!("unlisted except {}", unlisted_except.iter().map(|t| format!("only {t}")).collect::<Vec<_>>().join(", ")));
        }
        ids.publications.insert(oid(&r, "oid"), format!("publication {name}"));
        // After the tables it names, among the last objects made.
        s.add(Object {
            id: format!("publication {name}"),
            kind: Some(Kind::Statistics),
            create: vec![format!("create publication {name}{def}")],
            drop: vec![format!("drop publication {name}")],
            def,
            deps,
            extra,
            change: Change::Alter { blocks: false },
            ..Object::default()
        });
    }

    // A partition's copy of its parent's constraint is no object of its own, which Postgres makes
    // and drops with the parent's, but a comment on it is: made again where the parent's is.
    let mut copies: BTreeMap<u32, (String, String, u32)> = BTreeMap::new();
    for r in db
        .rows(
            "select co.oid, format('%I.%I', n.nspname, c.relname) as rel, format('%I', co.conname) as name, co.conparentid as parent
            from pg_constraint co join pg_class c on c.oid = co.conrelid join pg_namespace n on n.oid = c.relnamespace where not co.conislocal and co.conparentid <> 0",
        )
        .await?
    {
        copies.insert(oid(&r, "oid"), (r.text("rel").to_string(), r.text("name").to_string(), oid(&r, "parent")));
    }
    // Constraints that are no objects of their own: a column's not null (Postgres 18) and a
    // domain's constraints, which a comment can be on. Each comment is set again where what it is
    // on changes, which may make the constraint again.
    let mut held: BTreeMap<u32, (String, String)> = BTreeMap::new();
    for r in db
        .rows(&format!(
            "select co.oid, format('%I', co.conname) as name,
              case when co.contypid <> 0 then format('%I.%I', n.nspname, t.typname) end as domain,
              case when co.conrelid <> 0 then format('%I.%I', n.nspname, c.relname) end as rel,
              (select format('%I', a.attname) from pg_attribute a where a.attrelid = co.conrelid and a.attnum = co.conkey[1]) as col
            from pg_constraint co left join pg_class c on c.oid = co.conrelid left join pg_type t on t.oid = co.contypid
              join pg_namespace n on n.oid = coalesce(c.relnamespace, t.typnamespace)
            where ((co.contype = 'n' and co.conrelid <> 0) or co.contypid <> 0) and {ns}",
        ))
        .await?
    {
        let (name, at) = match (r.get("domain"), r.get("rel")) {
            (Some(domain), _) => (format!("type {domain}"), format!("constraint {} on domain {domain}", r.text("name"))),
            (None, Some(rel)) => (format!("column {rel}.{}", r.text("col")), format!("constraint {} on {rel}", r.text("name"))),
            _ => continue,
        };
        held.insert(oid(&r, "oid"), (name, at));
    }
    // What a migration made depend on an extension (`alter function f() depends on extension
    // citext`), which drops it with the extension.
    for r in db
        .rows(
            "select format('%s', d.classid::regclass) as cls, d.objid, o.type, o.identity, format('%I', x.extname) as ext
            from pg_depend d join pg_extension x on x.oid = d.refobjid, lateral pg_identify_object(d.classid, d.objid, 0) o
            where d.deptype = 'x' and d.refclassid = 'pg_extension'::regclass",
        )
        .await?
    {
        let Some(on) = ids.of(r.text("cls"), oid(&r, "objid"), 0) else { continue };
        let ext = format!("extension {}", r.text("ext"));
        let (word, identity) = (r.text("type"), r.text("identity"));
        s.add(Object {
            id: format!("depends {on} on {ext}"),
            kind: Some(Kind::Comment),
            owner: Some(on.clone()),
            def: String::new(),
            create: vec![format!("alter {word} {identity} depends on {ext}")],
            drop: vec![format!("alter {word} {identity} no depends on {ext}")],
            deps: [Some(on), s.objects.contains_key(&ext).then_some(ext)].into_iter().flatten().collect(),
            ..Object::default()
        });
    }

    // Comments on what is not a relation or a column, which are read with them.
    for r in db
        .rows(
            "select format('%s', d.classoid::regclass) as cls, d.objoid, d.description,
              (select t.typtype from pg_type t where d.classoid = 'pg_type'::regclass and t.oid = d.objoid) as typtype,
              (select p.prokind from pg_proc p where d.classoid = 'pg_proc'::regclass and p.oid = d.objoid) as prokind
            from pg_description d where d.objsubid = 0
              and (d.objoid >= 16384 or (d.classoid = 'pg_namespace'::regclass and d.objoid = 'public'::regnamespace and d.description <> 'standard public schema'))
              and d.classoid in ('pg_namespace'::regclass, 'pg_type'::regclass, 'pg_proc'::regclass, 'pg_constraint'::regclass, 'pg_trigger'::regclass, 'pg_policy'::regclass, 'pg_class'::regclass,
                'pg_collation'::regclass, 'pg_publication'::regclass, 'pg_rewrite'::regclass, 'pg_foreign_server'::regclass, 'pg_event_trigger'::regclass, 'pg_foreign_data_wrapper'::regclass, 'pg_statistic_ext'::regclass)",
        )
        .await?
    {
        if let (Some((rel, name, parent)), Some(text)) = (copies.get(&oid(&r, "objoid")).filter(|_| r.text("cls") == "pg_constraint"), r.get("description")) {
            let mut up = *parent;
            while let Some((_, _, p)) = copies.get(&up) {
                up = *p;
            }
            let Some(key) = ids.constraints.get(&up) else { continue };
            s.add(Object {
                id: format!("comment constraint {rel}.{name}"),
                kind: Some(Kind::Comment),
                owner: Some(format!("table {rel}")),
                def: text.to_string(),
                create: vec![format!("comment on constraint {name} on {rel} is {}", literal(text))],
                drop: vec![format!("comment on constraint {name} on {rel} is null")],
                deps: [key.clone()].into_iter().collect(),
                change: Change::Alter { blocks: false },
                ..Object::default()
            });
            continue;
        }
        // On a not null or a domain's constraint, or on the index a key keeps its rows in: set again
        // where what it is on changes.
        let again = |on: &str, owner: &str, s: &Schema| s.objects.get(owner).map(|o| format!("\n-- on {on}: {}", o.def)).unwrap_or_default();
        let index_of = ids.of(r.text("cls"), oid(&r, "objoid"), 0).filter(|t| r.text("cls") == "pg_class" && t.starts_with("constraint "));
        let special = match (r.text("cls"), held.get(&oid(&r, "objoid")), index_of) {
            ("pg_constraint", Some((owner, at)), _) => Some((format!("comment {at}"), owner.clone(), at.clone())),
            ("pg_class", _, Some(key)) => s.objects.get(&key).and_then(|k| k.extra.iter().find_map(|l| l.strip_prefix(INDEX_OF))).map(|index| (format!("comment index of {key}"), key.clone(), format!("index {index}"))),
            _ => None,
        };
        if let (Some((id, owner, on)), Some(text)) = (special, r.get("description")) {
            // A comment names the constraint. A column rename alone leaves its old name behind.
            if on.starts_with("constraint ") {
                if let Some(column) = s.objects.get_mut(&owner).filter(|c| c.kind == Some(Kind::Column)) {
                    column.extra.push(REQUESTED_NOT_NULL.into());
                }
            }
            let def = format!("{text}{}", again(&on, &owner, &s));
            s.add(Object {
                id,
                kind: Some(Kind::Comment),
                owner: Some(owner.clone()),
                def,
                create: vec![format!("comment on {on} is {}", literal(text))],
                drop: vec![format!("comment on {on} is null")],
                deps: [owner].into_iter().collect(),
                change: Change::Alter { blocks: false },
                ..Object::default()
            });
            continue;
        }
        let Some(target) = ids.of(r.text("cls"), oid(&r, "objoid"), 0) else { continue };
        let (kind, name) = target.split_once(' ').unwrap_or_default();
        let on_table = |rest: &str| {
            let name = super::last_written(rest);
            rest.strip_suffix(name.as_str()).and_then(|t| t.strip_suffix('.')).map(|table| format!("{name} on {table}"))
        };
        let on = match (r.text("cls"), kind) {
            ("pg_namespace", "schema") => Some(format!("schema {name}")),
            ("pg_type", "type") if r.text("typtype") == "d" => Some(format!("domain {name}")),
            ("pg_type", "type") => Some(format!("type {name}")),
            ("pg_proc", "function") if r.text("prokind") == "a" && name.ends_with("()") => Some(format!("aggregate {}(*)", &name[..name.len() - 2])),
            ("pg_proc", "function") => Some(format!("{} {name}", match r.text("prokind") { "p" => "procedure", "a" => "aggregate", _ => "function" })),
            ("pg_constraint", "constraint") => on_table(name).map(|n| format!("constraint {n}")),
            ("pg_trigger", "trigger") => on_table(name).map(|n| format!("trigger {n}")),
            ("pg_policy", "policy") => on_table(name).map(|n| format!("policy {n}")),
            ("pg_class", "index") => Some(format!("index {name}")),
            ("pg_class", "sequence") => Some(format!("sequence {name}")),
            ("pg_collation", "collation") => Some(format!("collation {name}")),
            ("pg_publication", "publication") => Some(format!("publication {name}")),
            ("pg_rewrite", "rule") => on_table(name).map(|n| format!("rule {n}")),
            ("pg_foreign_server", "server") => Some(format!("server {name}")),
            ("pg_event_trigger", "event") => Some(format!("event trigger {}", name.trim_start_matches("trigger "))),
            ("pg_foreign_data_wrapper", "foreign") => Some(format!("foreign data wrapper {}", name.trim_start_matches("data wrapper "))),
            ("pg_statistic_ext", "statistics") => Some(format!("statistics {name}")),
            _ => None,
        };
        let (Some(on), Some(text)) = (on, r.get("description")) else { continue };
        // The public schema's goes back to the one every database's is made with.
        let none = if target == "schema public" { literal("standard public schema") } else { "null".into() };
        s.add(Object {
            id: format!("comment {target}"),
            kind: Some(Kind::Comment),
            owner: Some(target.clone()),
            def: text.to_string(),
            create: vec![format!("comment on {on} is {}", literal(text))],
            drop: vec![format!("comment on {on} is {none}")],
            change: Change::Alter { blocks: false },
            ..Object::default()
        });
    }

    // Owners, where an object's isn't the role the plan runs as (a migration's objects are its
    // runner's): what a view, a security definer function and row-level security are checked as.
    // Changed in place, and given back to the runner where the target has no other owner.
    for r in db
        .rows(&format!(
            "select format('%s', k.classid::regclass) as cls, k.objid, o.type, o.identity, format('%I', pg_get_userbyid(k.owner)) as owner
            from ({}) k, lateral pg_identify_object(k.classid, k.objid, 0) o where k.owner <> {}",
            crate::catalog::owned_objects(),
            crate::catalog::runner()
        ))
        .await?
    {
        let target = match r.text("cls") {
            "pg_publication" => Some(format!("publication {}", r.text("identity"))),
            cls => ids.of(cls, oid(&r, "objid"), 0),
        };
        let Some(target) = target else { continue };
        let word = match r.text("type") {
            "composite type" => "type",
            "foreign-data wrapper" => "foreign data wrapper",
            "statistics object" => "statistics",
            other => other,
        };
        let (identity, role) = (r.text("identity"), r.text("owner"));
        s.add(Object {
            id: format!("owner {target}"),
            kind: Some(Kind::Grant),
            owner: Some(target.clone()),
            def: role.to_string(),
            create: vec![format!("alter {word} {identity} owner to {role}")],
            drop: vec![format!("alter {word} {identity} owner to current_user")],
            ..Object::default()
        });
    }

    // Default privileges, one object per grant, as the statements that make them: what every table,
    // sequence, function or type a role makes later is granted.
    for statement in crate::db::default_privileges(db).await? {
        let Some(rest) = statement.strip_prefix("alter default privileges ") else { continue };
        // What precedes the grant or the revoke: its role and schema, where it names them.
        let padded = format!(" {rest}");
        let undo = if let Some((head, tail)) = padded.split_once(" grant ") {
            let tail = tail.trim_end_matches(" with grant option");
            let Some((what, to)) = tail.rsplit_once(" to ") else { continue };
            format!("alter default privileges{head} revoke {what} from {to}")
        } else if let Some((head, tail)) = padded.split_once(" revoke ") {
            let Some((what, from)) = tail.rsplit_once(" from ") else { continue };
            format!("alter default privileges{head} grant {what} to {from}")
        } else {
            continue;
        };
        s.add(Object {
            id: format!("default privileges {}", rest.trim_end_matches(" with grant option")),
            kind: Some(Kind::Grant),
            def: rest.ends_with(" with grant option").to_string(),
            create: vec![statement.clone()],
            drop: vec![undo],
            ..Object::default()
        });
    }

    // Array types stand for their element type.
    for r in db.rows("select t.oid, t.typelem from pg_type t where t.oid >= 16384 and t.typcategory = 'A' and t.typelem <> 0").await? {
        if let Some(id) = ids.types.get(&oid(&r, "typelem")).cloned() {
            ids.types.insert(oid(&r, "oid"), id);
        }
    }

    // What each object depends on, as the server records it.
    for r in db
        .rows(
            "select format('%s', d.classid::regclass) as cls, d.objid, d.objsubid, format('%s', d.refclassid::regclass) as rcls, d.refobjid, d.refobjsubid, d.deptype
            from pg_depend d where d.deptype in ('n', 'a') and d.objid >= 16384 and d.refobjid >= 16384",
        )
        .await?
    {
        let from = ids.of(r.text("cls"), oid(&r, "objid"), r.text("objsubid").parse().unwrap_or(0));
        let to = ids.of(r.text("rcls"), oid(&r, "refobjid"), r.text("refobjsubid").parse().unwrap_or(0));
        if let (Some(from), Some(to)) = (from, to) {
            // A sequence a column owns goes with the column, which its owner object says, while the
            // column's default uses the sequence: made first, and dropped after the default goes.
            let owned_by = r.text("deptype") == "a" && from.starts_with("sequence ") && to.starts_with("column ");
            if from != to && !owned_by {
                if let Some(o) = s.objects.get_mut(&from) {
                    o.deps.insert(to);
                }
            }
        }
    }
    // Each conversion a stored expression makes by a function of a user's, read from the expression's
    // own tree, a `FuncExpr` whose form is a cast's, where the server records a dependency on the
    // function: its printed text can't tell a cast from a call. Where a cast now converts that way,
    // the expression converts by that cast, and is made after it; where none does, the cast it was
    // made with has been replaced or dropped since, and its `::`, as the server prints it, would now
    // convert by another, or by none, so it can't be made again.
    let mut by_cast: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if !db.is_dsql() {
        for r in db
            .rows(
                r"select distinct format('%s', d.classid::regclass) as cls, d.objid, d.objsubid, format('%s', f.oid::regprocedure) as func, format_type(f.proargtypes[0], null) as src, format_type(m[1]::oid, null) as tgt,
                  (select string_agg(c.oid::text, ',') from pg_cast c where c.castfunc = f.oid and c.casttarget = m[1]::oid) as casts,
                  (select format('%s', c.castfunc::regprocedure) from pg_cast c where c.castsource = f.proargtypes[0] and c.casttarget = m[1]::oid and c.castfunc <> 0) as now
                from pg_depend d join pg_proc f on d.refclassid = 'pg_proc'::regclass and f.oid = d.refobjid
                cross join lateral regexp_matches(coalesce(case d.classid
                    when 'pg_class'::regclass then (select coalesce(i.indexprs::text, '') || ' ' || coalesce(i.indpred::text, '') from pg_index i where i.indexrelid = d.objid)
                    when 'pg_rewrite'::regclass then (select w.ev_action::text || ' ' || coalesce(w.ev_qual::text, '') from pg_rewrite w where w.oid = d.objid)
                    when 'pg_attrdef'::regclass then (select a.adbin::text from pg_attrdef a where a.oid = d.objid)
                    when 'pg_constraint'::regclass then (select k.conbin::text from pg_constraint k where k.oid = d.objid)
                    when 'pg_policy'::regclass then (select coalesce(p.polqual::text, '') || ' ' || coalesce(p.polwithcheck::text, '') from pg_policy p where p.oid = d.objid)
                    when 'pg_trigger'::regclass then (select t.tgqual::text from pg_trigger t where t.oid = d.objid)
                    when 'pg_proc'::regclass then (select coalesce(g.prosqlbody::text, '') || ' ' || coalesce(g.proargdefaults::text, '') from pg_proc g where g.oid = d.objid)
                    when 'pg_statistic_ext'::regclass then (select x.stxexprs::text from pg_statistic_ext x where x.oid = d.objid)
                  end, ''), '\{FUNCEXPR :funcid ' || f.oid || ' :funcresulttype (\d+) [^{]*?:funcformat [12] ', 'g') m
                where d.deptype = 'n' and d.objid >= 16384 and f.oid >= 16384",
            )
            .await?
        {
            let Some(id) = ids.of(r.text("cls"), oid(&r, "objid"), r.text("objsubid").parse().unwrap_or(0)) else { continue };
            // One function may convert from several sources to one target, each a cast of its own, and
            // an extension's cast is the extension's: every one there is stands for the conversion.
            match r.get("casts") {
                Some(casts) => {
                    let made = casts.split(',').filter_map(|c| ids.of("pg_cast", c.parse().unwrap_or(0), 0));
                    by_cast.entry(id).or_default().extend(made);
                }
                None => {
                    let now = match r.get("now") {
                        Some(now) => format!("which the cast between them has replaced with {now}"),
                        None => "which no cast uses now".to_string(),
                    };
                    let why = format!("It converts {} to {} by {}, {now}, so made again it would convert another way", r.text("src"), r.text("tgt"), r.text("func"));
                    if let Some(o) = s.objects.get_mut(&id) {
                        o.unmakeable.get_or_insert(why);
                    }
                }
            }
        }
    }
    // What may convert by a cast of a user's is made after it ([`Object::casts`]): an expression that
    // converts by it, as its tree shows, and, by a guess, an expression, column or function that holds
    // a value of the cast's source type (it depends on the type, or on a column of it), as a cast
    // with inout or no function leaves no record, nor does a function whose body is a string. Each
    // guess is taken only where it closes no circle with the records and the edges taken before it,
    // the conversions the trees show first, so that a guess never pushes out an edge a conversion
    // needs, nor reverses an order the records give (a cast's function that calls a function of its
    // source type).
    // A source of an array type is known by its id once array types have theirs, above.
    let cast_from: BTreeMap<String, String> = cast_sources.iter().filter_map(|(c, source)| ids.types.get(source).map(|t| (c.clone(), t.clone()))).collect();
    let holds = |o: &Object| -> BTreeSet<String> {
        let mut types: BTreeSet<String> = o.deps.clone();
        for d in &o.deps {
            if let Some(c) = s.objects.get(d).filter(|c| c.kind == Some(Kind::Column)) {
                types.extend(c.deps.iter().cloned());
            }
        }
        types
    };
    let mut edges: Vec<(String, String)> = by_cast.iter().flat_map(|(o, cs)| cs.iter().map(move |c| (o.clone(), c.clone()))).collect();
    for o in s.objects.values() {
        if matches!(o.kind, Some(Kind::Index | Kind::View | Kind::Constraint | Kind::Column | Kind::ColumnSetting | Kind::Policy | Kind::Trigger | Kind::Rule | Kind::Statistics | Kind::Function)) {
            let held = holds(o);
            edges.extend(cast_from.iter().filter(|(c, source)| **c != o.id && held.contains(*source)).map(|(c, _)| (o.id.clone(), c.clone())));
        }
    }
    let reaches = |casts: &BTreeMap<String, BTreeSet<String>>, from: &str, to: &str| -> bool {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut next: Vec<&str> = vec![from];
        while let Some(at) = next.pop() {
            if at == to {
                return true;
            }
            if !seen.insert(at) {
                continue;
            }
            if let Some(o) = s.objects.get(at) {
                next.extend(o.deps.iter().map(String::as_str));
                if o.inline {
                    next.extend(o.owner.as_deref());
                }
            }
            next.extend(casts.get(at).into_iter().flatten().map(String::as_str));
        }
        false
    };
    let mut casts: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (o, c) in edges {
        if !reaches(&casts, &c, &o) {
            casts.entry(o).or_default().insert(c);
        }
    }
    for (id, casts) in casts {
        if let Some(o) = s.objects.get_mut(&id) {
            o.casts = casts;
        }
    }
    // What holds a value of a relation's row type in a stored expression, as a dependency on the
    // type records it: on the row type itself, or on a type carrying it (an array, a domain, a range,
    // a composite type or a table with a column of it). Postgres refuses to rewrite the relation (a
    // change of a column's type, a column added with a default) under a view's query or a column's
    // default that does, and under a function's SQL-standard body or argument default that does, a
    // parameter of the row type the body reads included (14.25, 15.20, 16.16, 17.12, 18.7 and
    // later). A function depends on the types of its arguments and result too, which its stored text
    // names by oid only where its body or a default holds them. A generated column is made again
    // around a change of what it reads, as its own rule says.
    for r in db
        .rows(
            "with recursive edges(inner_type, outer_type) as (
                select typelem, oid from pg_type where typelem <> 0 and typsubscript = 'array_subscript_handler'::regproc
                union all select typbasetype, oid from pg_type where typtype = 'd'
                union all select rngsubtype, rngtypid from pg_range
                union all select rngtypid, rngmultitypid from pg_range
                union all select a.atttypid, c.reltype from pg_attribute a join pg_class c on c.oid = a.attrelid where a.attnum > 0 and not a.attisdropped and c.reltype <> 0
              ), carried(type, rel) as (
                select reltype, oid from pg_class where reltype <> 0 and oid >= 16384
                union select e.outer_type, c.rel from carried c join edges e on e.inner_type = c.type
              )
            select distinct format('%s', d.classid::regclass) as cls, d.objid, c.rel
            from pg_depend d join carried c on d.refclassid = 'pg_type'::regclass and d.refobjid = c.type
              left join pg_proc p on d.classid = 'pg_proc'::regclass and p.oid = d.objid
              left join pg_attrdef ad on d.classid = 'pg_attrdef'::regclass and ad.oid = d.objid
            where d.deptype = 'n' and d.classid in ('pg_proc'::regclass, 'pg_rewrite'::regclass, 'pg_attrdef'::regclass)
              and not exists (select 1 from pg_attribute a where a.attrelid = ad.adrelid and a.attnum = ad.adnum and a.attgenerated <> '')
              and (d.classid <> 'pg_proc'::regclass or concat(p.prosqlbody::text, ' ', p.proargdefaults::text) ~ (E'\\\\m' || c.type || E'\\\\M'))",
        )
        .await?
    {
        let (Some(holder), Some(rel)) = (ids.of(r.text("cls"), oid(&r, "objid"), 0), ids.of("pg_class", oid(&r, "rel"), 0)) else { continue };
        if let Some(o) = s.objects.get_mut(&holder).filter(|o| matches!(o.kind, Some(Kind::Function | Kind::View | Kind::Rule | Kind::Column))) {
            let line = format!("{}{rel}", super::HOLDS_ROW);
            if !o.extra.contains(&line) {
                o.extra.push(line);
            }
        }
    }
    // A table's copy of another's check is no object of its own, but holds what it calls: the
    // table carries that, read off the copy itself, whichever ancestor the check came down from.
    for r in db
        .rows(
            "select co.conrelid, format('%s', d.refclassid::regclass) as rcls, d.refobjid, d.refobjsubid
            from pg_constraint co join pg_depend d on d.classid = 'pg_constraint'::regclass and d.objid = co.oid and d.deptype = 'n'
            where co.contype = 'c' and co.coninhcount > 0 and not (d.refclassid = 'pg_class'::regclass and d.refobjid = co.conrelid) and d.refobjid >= 16384",
        )
        .await?
    {
        let (Some(table), Some(read)) = (ids.of("pg_class", oid(&r, "conrelid"), 0), ids.of(r.text("rcls"), oid(&r, "refobjid"), r.text("refobjsubid").parse().unwrap_or(0))) else { continue };
        if let Some(o) = s.objects.get_mut(&table) {
            let line = format!("{COPY_READS}{read}");
            if !o.extra.contains(&line) {
                o.extra.push(line);
            }
        }
    }
    // An expression index's statistics depend on what its index reads: the server's rebuild of the
    // index around a change of one of them loses them, and the plan sets them again after.
    let index_columns: Vec<(String, BTreeSet<String>)> = s
        .objects
        .values()
        .filter(|o| o.kind == Some(Kind::ColumnSetting) && o.id.starts_with("statistics index "))
        .filter_map(|o| Some((o.id.clone(), s.objects.get(o.owner.as_deref()?)?.deps.iter().filter(|d| d.starts_with("column ")).cloned().collect())))
        .collect();
    for (id, columns) in index_columns {
        if let Some(o) = s.objects.get_mut(&id) {
            o.deps.extend(columns);
        }
    }
    // A schema's objects depend on it, as the records say; a column depends on nothing of its own
    // table, which creating the table makes, but a generated column on the columns it reads, which
    // an added or a renamed one must be first.
    let tables: BTreeSet<String> = s.objects.values().filter(|o| o.kind == Some(Kind::Table)).map(|o| o.id.clone()).collect();
    for o in s.objects.values_mut() {
        if let Some(owner) = o.owner.clone() {
            if tables.contains(&owner) && o.kind == Some(Kind::Column) {
                let generated = parse_column(&o.def).generated.is_some();
                o.deps.retain(|d| (generated || !d.starts_with(&format!("column {}.", owner.trim_start_matches("table ")))) && *d != owner);
            }
        }
    }
    // A check that calls a function of its own table's row can't be made with the table, before the
    // function: it is added after both. So is a column of a domain whose check calls one that reads
    // the column's table.
    let late: Vec<(String, String)> = s
        .objects
        .values()
        .filter(|o| matches!(o.kind, Some(Kind::Constraint | Kind::Column)) && o.inline)
        .filter(|o| {
            let table = o.owner.clone().unwrap_or_default();
            let reads_table = |d: &String| d.starts_with("function ") && s.objects.get(d).is_some_and(|f| f.deps.contains(&table));
            o.deps.iter().any(|d| reads_table(d) || (d.starts_with("type ") && s.objects.get(d).is_some_and(|t| t.def.starts_with("domain ") && t.deps.iter().any(reads_table))))
        })
        .map(|o| (o.id.clone(), o.owner.clone().unwrap_or_default()))
        .collect();
    for (id, table) in late {
        let Some(o) = s.objects.get_mut(&id) else { continue };
        o.inline = false;
        let line = o.create.first().and_then(|c| c.split_once(" add ")).map(|(_, l)| l.strip_prefix("column ").unwrap_or(l).to_string()).unwrap_or_default();
        if let Some(t) = s.objects.get_mut(&table) {
            if let Some(create) = t.create.first_mut() {
                for (from, to) in [(format!("\n  {line},"), String::new()), (format!(",\n  {line}\n"), "\n".to_string())] {
                    if create.contains(&from) {
                        *create = create.replacen(&from, &to, 1);
                        break;
                    }
                }
            }
        }
    }
    // An expression names a function by its name alone, which a new signature keeps, while the
    // server binds it to one signature: what calls a function says which, so that it changes
    // when the function it calls is dropped for another.
    for o in s.objects.values_mut() {
        if !matches!(o.kind, Some(Kind::Column | Kind::View | Kind::Constraint | Kind::Index | Kind::Policy | Kind::Trigger | Kind::Rule)) {
            continue;
        }
        let calls: Vec<&String> = o.deps.iter().filter(|d| d.starts_with("function ")).collect();
        if !calls.is_empty() {
            o.def.push_str(&format!("{CALLS}{}", calls.iter().map(|c| c.trim_start_matches("function ")).collect::<Vec<_>>().join(", ")));
        }
    }
    // A column's type change makes its check constraints and partial indexes again from their
    // rendering, which is not always the expression the target stores (a list a varchar is kept
    // to), and an enum swapped for a new one cannot convert a column while a check compares it with
    // a label of the old type: those are dropped around the change and made again after it from
    // the target's own statements. Each column and enum carries them, `AROUND`-prefixed.
    let mut around: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for o in s.objects.values() {
        let expression = match o.kind {
            Some(Kind::Constraint) => bare(&o.def).starts_with("CHECK ") || bare(&o.def).starts_with("EXCLUDE "),
            Some(Kind::Index) => bare(&o.def).contains(" WHERE "),
            _ => false,
        };
        if !expression {
            continue;
        }
        for d in &o.deps {
            if d.starts_with("column ") || d.starts_with("type ") {
                around.entry(d.clone()).or_default().push(o.id.clone());
            }
        }
    }
    // The columns of each type.
    let mut columns_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for o in s.objects.values().filter(|o| o.kind == Some(Kind::Column)) {
        for t in o.deps.iter().filter(|d| d.starts_with("type ")) {
            columns_of.entry(t.clone()).or_default().push(o.id.clone());
        }
    }
    for (id, o) in s.objects.clone() {
        let mut on: BTreeSet<String> = around.get(&id).cloned().unwrap_or_default().into_iter().collect();
        if o.kind == Some(Kind::Type) && o.def.starts_with("enum (") {
            for c in columns_of.get(&id).into_iter().flatten() {
                on.extend(around.get(c).cloned().unwrap_or_default());
            }
            // What calls a function taking or giving the type is the plan's to make again, with
            // the function.
            let functions: BTreeSet<&String> = s.objects.values().filter(|f| f.kind == Some(Kind::Function) && f.deps.contains(&id)).map(|f| &f.id).collect();
            on.retain(|a| !s.objects.get(a).is_some_and(|a| a.deps.iter().any(|d| functions.contains(d))));
        } else if o.kind != Some(Kind::Column) {
            continue;
        }
        // A partition's index under one made again goes and comes with it.
        let lines: Vec<String> = on.iter().filter_map(|a| s.objects.get(a)).filter(|a| !a.goes_with.as_ref().is_some_and(|g| on.contains(g))).map(|a| around_line(a)).collect();
        if let Some(o) = s.objects.get_mut(&id) {
            o.extra.extend(lines);
        }
    }
    // What names an enum's label uses it, as a default or a check does: a view, a policy, a
    // trigger's condition, an index's predicate, a function, and a partition's bound over a column
    // of the type. A label added in the plan that one of them uses is committed before them, a
    // migration of its own: Postgres refuses a value in the transaction that adds it.
    // The columns a partitioned table is partitioned by.
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for r in db
        .rows(
            "select format('%I.%I', n.nspname, c.relname) as rel, format('%I', a.attname) as col
            from pg_partitioned_table p join pg_class c on c.oid = p.partrelid join pg_namespace n on n.oid = c.relnamespace
              join pg_attribute a on a.attrelid = p.partrelid and a.attnum = any(p.partattrs::int2[])",
        )
        .await?
    {
        keys.insert(format!("column {}.{}", r.text("rel"), r.text("col")));
    }
    let enum_type = |d: &String| s.objects.get(d).is_some_and(|t| t.def.starts_with("enum ("));
    let mut uses: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut enums_of: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for o in s.objects.values() {
        for t in o.deps.iter().filter(|d| enum_type(d)) {
            if o.kind == Some(Kind::Column) {
                if let Some(table) = &o.owner {
                    enums_of.entry(table.clone()).or_default().insert(t.clone());
                }
            } else {
                uses.entry(t.clone()).or_default().push(format!("{USES}{}", o.def.replace('\n', " ")));
            }
        }
    }
    // A partition of a table partitioned by an enum waits for the type's change, which commits a
    // label its bound names before it.
    let mut keyed: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for o in s.objects.values().filter(|o| keys.contains(&o.id)) {
        for t in o.deps.iter().filter(|d| enum_type(d)) {
            keyed.entry(o.owner.clone().unwrap_or_default()).or_default().insert(t.clone());
        }
    }
    let mut waits: Vec<(String, BTreeSet<String>)> = Vec::new();
    for o in s.objects.values().filter(|o| o.kind == Some(Kind::Table)) {
        let Some(parent) = o.def.lines().find_map(|l| l.strip_prefix("partition of ")).and_then(split_qualified).map(|(p, _)| format!("table {p}")) else { continue };
        for t in enums_of.get(&parent).into_iter().flatten() {
            uses.entry(t.clone()).or_default().push(format!("{USES}{}", o.def.replace('\n', " ")));
        }
        if let Some(types) = keyed.get(&parent) {
            waits.push((o.id.clone(), types.clone()));
        }
    }
    for (id, types) in waits {
        if let Some(o) = s.objects.get_mut(&id) {
            o.deps.extend(types);
        }
    }
    for (id, lines) in uses {
        if let Some(o) = s.objects.get_mut(&id) {
            o.extra.extend(lines);
        }
    }
    // What else an enum made again takes to the new type: a domain over it is made again with its
    // columns moved to it, its grants and comment set again, and a composite type's attribute of it
    // changes type, the columns of the composite type moved through their text around the change.
    // (A function taking or giving it is the planner's to make again around the change.)
    let split = |id: &str| -> Option<(String, String)> {
        let rest = id.strip_prefix("column ")?;
        let column = super::last_written(rest);
        Some((rest.strip_suffix(column.as_str())?.strip_suffix('.')?.to_string(), column))
    };
    // The columns of a type, each its table, its name, its type (the type or an array of it) and
    // its default (or none), as fields of the line that carries them. A partition's column, and a
    // column a table inherits, is its parent's, which changes it.
    let users = |s: &Schema, ty: &str| -> Vec<String> {
        s.objects
            .values()
            .filter(|c| c.kind == Some(Kind::Column) && c.deps.contains(ty) && c.owner.as_deref().is_some_and(|w| w.starts_with("table ")) && !c.extra.iter().any(|l| l == "partition" || l == "inherited"))
            .filter_map(|c| {
                let parts = parse_column(&c.def);
                split(&c.id).map(|(t, n)| [t, n, parts.ty, parts.default.unwrap_or_default()])
            })
            .flatten()
            .collect()
    };
    // A composite type's attribute changes only with no column of the type: each carries the
    // columns, which its change moves through their text.
    // A column of it a table holds from another (a child's, a partition's) moves with that one's,
    // but a default of its own, which no cast takes to text or to the type set aside, comes off
    // first and back after: each carried as a held column, with its default.
    let held = |s: &Schema, ty: &str| -> Vec<String> {
        s.objects
            .values()
            .filter(|c| c.kind == Some(Kind::Column) && c.deps.contains(ty) && c.owner.as_deref().is_some_and(|w| w.starts_with("table ")) && c.extra.iter().any(|l| l == "partition" || l == "inherited"))
            .filter_map(|c| {
                let parts = parse_column(&c.def);
                let default = parts.default?;
                split(&c.id).map(|(t, n)| format!("{HELD_COLUMN}{t}{SEP}{n}{SEP}{}{SEP}{default}", parts.ty))
            })
            .collect()
    };
    let mut used: BTreeMap<String, String> = BTreeMap::new();
    let mut held_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for a in s.objects.values().filter(|o| o.def.starts_with("composite (") || (o.kind == Some(Kind::Column) && o.owner.as_deref().is_some_and(|w| w.starts_with("type ")))) {
        let ty = if a.kind == Some(Kind::Type) { a.id.as_str() } else { a.owner.as_deref().unwrap_or_default() };
        let fields = users(&s, ty);
        if !fields.is_empty() {
            used.insert(a.id.clone(), format!("{USED_BY}{}", fields.join(SEP)));
        }
        let lines = held(&s, ty);
        if !lines.is_empty() {
            held_by.insert(a.id.clone(), lines);
        }
    }
    for (id, lines) in held_by {
        if let Some(o) = s.objects.get_mut(&id) {
            o.extra.extend(lines);
        }
    }
    // A domain carries its own columns, which a change of its base type moves.
    let mut own: BTreeMap<String, String> = BTreeMap::new();
    for d in s.objects.values().filter(|o| o.def.starts_with("domain ")) {
        let fields = users(&s, &d.id);
        if !fields.is_empty() {
            own.insert(d.id.clone(), format!("{COLUMNS_OF}{}", fields.join(SEP)));
        }
    }
    for (id, line) in own {
        if let Some(o) = s.objects.get_mut(&id) {
            o.extra.push(line);
        }
    }
    // A domain an attribute of a composite type has carries that type's columns, which a change
    // that checks its values moves.
    for d in s.objects.values().filter(|o| o.def.starts_with("domain ")) {
        let mut fields: Vec<String> = Vec::new();
        for a in s.objects.values().filter(|o| o.kind == Some(Kind::Column) && o.deps.contains(&d.id)) {
            if let Some(owner) = a.owner.as_deref().filter(|w| w.starts_with("type ")) {
                fields.extend(users(&s, owner));
            }
        }
        if !fields.is_empty() {
            used.insert(d.id.clone(), format!("{USED_BY}{}", fields.join(SEP)));
        }
    }
    for (id, line) in used {
        if let Some(o) = s.objects.get_mut(&id) {
            o.extra.push(line);
        }
    }
    let mut carried: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut unhooked: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for t in s.objects.values().filter(|o| o.def.starts_with("enum (")).map(|o| o.id.clone()).collect::<Vec<_>>() {
        // A column whose default calls a function taking or giving the type has the default taken
        // off and set again by the plan, around the function: its line carries none.
        let functions: BTreeSet<&String> = s.objects.values().filter(|f| f.kind == Some(Kind::Function) && f.deps.contains(&t)).map(|f| &f.id).collect();
        let calls = |line: &str| -> bool {
            let mut fields = line.split(SEP);
            let (Some(rel), Some(col)) = (fields.next(), fields.next()) else { return false };
            s.objects.get(&format!("column {rel}.{col}")).is_some_and(|c| c.deps.iter().any(|d| functions.contains(d)))
        };
        let lines: Vec<String> = s.objects[&t].extra.iter().map(|l| if is_column_line(l) && calls(l) { l.splitn(4, SEP).take(3).chain([""]).collect::<Vec<_>>().join(SEP) } else { l.clone() }).collect();
        unhooked.insert(t.clone(), lines);
        let mut lines = Vec::new();
        for d in s.objects.values().filter(|o| o.def.starts_with("domain ") && o.deps.contains(&t)) {
            lines.push(domain_line(&s, d, &users));
        }
        // A composite type's attribute of the type, or of a domain over it, which the domain's
        // making again leaves on the old one.
        let domains: BTreeSet<&String> = s.objects.values().filter(|o| o.def.starts_with("domain ") && o.deps.contains(&t)).map(|o| &o.id).collect();
        for a in s.objects.values().filter(|o| o.kind == Some(Kind::Column) && (o.deps.contains(&t) || o.deps.iter().any(|d| domains.contains(d))) && o.owner.as_deref().is_some_and(|w| w.starts_with("type "))) {
            lines.extend(attribute_line(&s, a, &users));
            let composite = a.owner.as_deref().and_then(|w| w.strip_prefix("type ")).unwrap_or_default();
            for table in s.objects.values().filter(|o| o.kind == Some(Kind::Table) && o.extra.iter().any(|l| l.strip_prefix("of ") == Some(composite))) {
                let line = format!("{TYPED_TABLE}{}{SEP}{composite}", table.id.strip_prefix("table ").unwrap_or_default());
                if !lines.contains(&line) {
                    lines.push(line);
                }
            }
        }
        carried.insert(t, lines);
    }
    for (id, lines) in unhooked {
        if let Some(o) = s.objects.get_mut(&id) {
            o.extra = lines;
        }
    }
    // A domain carries the composite types' attributes of it and the domains over it, which its
    // base type's change moves.
    for d in s.objects.values().filter(|o| o.def.starts_with("domain ")).map(|o| o.id.clone()).collect::<Vec<_>>() {
        let mut lines: Vec<String> = s.objects.values().filter(|o| o.kind == Some(Kind::Column) && o.deps.contains(&d) && o.owner.as_deref().is_some_and(|w| w.starts_with("type "))).filter_map(|a| attribute_line(&s, a, &users)).collect();
        for child in s.objects.values().filter(|o| o.def.starts_with("domain ") && o.deps.contains(&d)) {
            lines.push(domain_line(&s, child, &users));
        }
        carried.entry(d).or_default().extend(lines);
    }
    for (id, lines) in carried {
        if let Some(o) = s.objects.get_mut(&id) {
            o.extra.extend(lines);
        }
    }
    // A schema's owner gives up its own usage after everything else in the schema is made, which
    // a role that is no superuser can't reach without it.
    let revokes: Vec<(String, String)> = s.objects.values().filter(|o| o.id.ends_with(" from its owner") && o.owner.as_deref().is_some_and(|w| w.starts_with("schema "))).map(|o| (o.id.clone(), o.owner.clone().unwrap_or_default())).collect();
    for (id, schema) in revokes {
        let inside = format!(" {}.", schema.trim_start_matches("schema "));
        let rest: BTreeSet<String> = s.objects.keys().filter(|k| **k != id && k.contains(&inside)).cloned().collect();
        if let Some(o) = s.objects.get_mut(&id) {
            o.after.extend(rest);
        }
    }
    // A table's revoke of what it is given as it is made takes its columns' privileges too, so a
    // column's grant comes after it.
    let as_made: Vec<(String, String)> = s.objects.values().filter(|o| o.extra.iter().any(|l| l == super::AS_MADE)).filter_map(|o| Some((o.owner.clone()?, o.id.clone()))).collect();
    let column_grants: Vec<(String, String)> = s
        .objects
        .values()
        .filter(|o| o.kind == Some(Kind::Grant) && o.create.iter().any(|c| c.starts_with("grant ") && c.contains(" on table ")))
        .filter_map(|o| Some((o.id.clone(), s.objects.get(o.owner.as_ref()?).filter(|c| c.kind == Some(Kind::Column))?.owner.clone()?)))
        .collect();
    for (id, table) in column_grants {
        let revokes: Vec<String> = as_made.iter().filter(|(t, _)| *t == table).map(|(_, r)| r.clone()).collect();
        if let Some(o) = s.objects.get_mut(&id) {
            o.after.extend(revokes);
        }
    }
    // An enum or a domain made again takes its grants, revokes, owner and comment back, which a new
    // type lacks.
    let mut metadata: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for o in s.objects.values().filter(|o| matches!(o.kind, Some(Kind::Grant | Kind::Comment))) {
        if let Some(t) = o.owner.as_ref().filter(|t| s.objects.get(*t).is_some_and(|t| t.def.starts_with("enum (") || t.def.starts_with("domain "))) {
            metadata.entry(t.clone()).or_default().extend(o.create.iter().map(|c| format!("{AGAIN}{c}")));
        }
    }
    for (id, lines) in metadata {
        if let Some(o) = s.objects.get_mut(&id) {
            o.extra.extend(lines);
        }
    }
    Ok(s)
}

/// Whether `text` names an enum's label (`'b'` as written in the type), as a literal or as an
/// element of an array's (`'{a,b}'`, `'{"b c"}'`, `'{"b,c"}'`).
fn names_label(text: &str, label: &str) -> bool {
    if text.contains(label) {
        return true;
    }
    let bare = label.trim_start_matches('\'').trim_end_matches('\'').replace("''", "'");
    string_literals(text).iter().filter(|l| l.starts_with('{') && l.ends_with('}')).any(|l| array_elements(l).contains(&bare))
}

/// The values of the string literals in `text` (`'it''s'` as `it's`).
fn string_literals(text: &str) -> Vec<String> {
    let (mut out, mut cur, mut inside) = (Vec::new(), String::new(), false);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match (ch, inside) {
            ('\'', false) => inside = true,
            ('\'', true) if chars.peek() == Some(&'\'') => {
                chars.next();
                cur.push('\'');
            }
            ('\'', true) => {
                inside = false;
                out.push(std::mem::take(&mut cur));
            }
            (_, true) => cur.push(ch),
            _ => {}
        }
    }
    out
}

/// The elements of an array's literal (`{a,"b,c",{d}}`), each its value: a quoted one unquoted and
/// unescaped, an unquoted one trimmed, and a nested array's among them.
fn array_elements(literal: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted, mut was_quoted, mut escaped) = (Vec::new(), String::new(), false, false, false);
    for ch in literal.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            // Space around a quoted element is no part of it.
            '"' => {
                if !quoted && !was_quoted {
                    cur.clear();
                }
                quoted = !quoted;
                was_quoted = true;
            }
            c if c.is_whitespace() && was_quoted && !quoted => {}
            '{' | '}' | ',' if !quoted => {
                let value = if was_quoted { cur.clone() } else { cur.trim().to_string() };
                if was_quoted || !value.is_empty() {
                    out.push(value);
                }
                cur.clear();
                was_quoted = false;
            }
            _ => cur.push(ch),
        }
    }
    out
}

/// A list of string literals, `'a', 'b, c'`, each as written: the commas inside a literal are its own.
fn literal_list(list: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted) = (Vec::new(), String::new(), false);
    for ch in list.chars() {
        match ch {
            '\'' => {
                quoted = !quoted;
                cur.push(ch);
            }
            ',' if !quoted => out.push(std::mem::take(&mut cur).trim().to_string()),
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// A qualified name's schema and name, as the reader writes them (`public."My Table"`).
fn split_name(qualified: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    for (k, c) in qualified.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '.' if !quoted => return Some((&qualified[..k], &qualified[k + 1..])),
            _ => {}
        }
    }
    None
}

/// The tables that `from` has in one schema and `to` has in another, under the same name and with
/// the same columns, as `(from's name, to's)`: each one table moved, keeping its rows, rather than
/// one dropped and another created.
pub fn moved(from: &Schema, to: &Schema) -> Vec<(String, String)> {
    let shape = |schema: &Schema, id: &str| -> Option<(String, Vec<(String, String)>)> {
        let (_, name) = split_name(id.strip_prefix("table ")?)?;
        let mut columns: Vec<(String, String)> = schema
            .objects
            .values()
            .filter(|o| o.kind == Some(Kind::Column) && o.owner.as_deref() == Some(id))
            .map(|o| (o.id.rsplit('.').next().unwrap_or_default().to_string(), parse_column(&o.def).ty))
            .collect();
        columns.sort();
        Some((name.to_string(), columns))
    };
    let tables = |a: &Schema, b: &Schema| -> Vec<(String, (String, Vec<(String, String)>))> {
        a.objects.values().filter(|o| o.kind == Some(Kind::Table) && !b.objects.contains_key(&o.id)).filter_map(|o| Some((o.id.clone(), shape(a, &o.id)?))).collect()
    };
    let (gone, come) = (tables(from, to), tables(to, from));
    let mut out = Vec::new();
    for (old, key) in &gone {
        let same: Vec<&String> = come.iter().filter(|(_, k)| k == key).map(|(id, _)| id).collect();
        let rivals = gone.iter().filter(|(_, k)| k == key).count();
        if same.len() == 1 && rivals == 1 {
            out.push((old.trim_start_matches("table ").to_string(), same[0].trim_start_matches("table ").to_string()));
        }
    }
    out
}

/// The statements that rename, with the tables `renamed` renames (each its old name and new name,
/// and its old id and new id, in `current`'s and `target`'s), what Postgres named after each: its
/// constraints, indexes and sequences (`users_pkey`), where the target names them after the new
/// name. A sequence keeps its value, and no index is built again. They follow the tables' renames.
pub fn derived_renames(current: &Schema, target: &Schema, renamed: &[(String, String, String, String)]) -> Vec<String> {
    // The text after the last dot outside quotes, and what is before it.
    let last = |rest: &str| -> (String, String) {
        let mut quoted = false;
        let mut at = None;
        for (k, ch) in rest.char_indices() {
            match ch {
                '"' => quoted = !quoted,
                '.' if !quoted => at = Some(k),
                _ => {}
            }
        }
        at.map_or((String::new(), rest.to_string()), |k| (rest[..k].to_string(), rest[k + 1..].to_string()))
    };
    let mut out = Vec::new();
    for (old, new, old_table, new_table) in renamed {
        let related = |o: &Object| o.owner.as_deref() == Some(old_table.as_str()) || o.goes_with.as_ref().is_some_and(|c| current.objects.get(c).is_some_and(|c| c.owner.as_deref() == Some(old_table.as_str())));
        let new_rel = new_table.strip_prefix("table ").unwrap_or(new_table);
        let old_rel = old_table.strip_prefix("table ").unwrap_or(old_table);
        for o in current.objects.values().filter(|o| matches!(o.kind, Some(Kind::Constraint | Kind::Index | Kind::Sequence)) && related(o)) {
            let Some((word, rest)) = o.id.split_once(' ') else { continue };
            let (prefix, name) = last(rest);
            let made = renamed_name(&name, old, new);
            let wanted = declared::quote_ident(&made);
            let at = if o.kind == Some(Kind::Constraint) { new_rel.to_string() } else { prefix.clone() };
            // Renamed only onto what the target has under that name for the renamed table, and only
            // where the target doesn't keep it under the name it has: an index on the table, or a
            // sequence the same column owns or takes its default from. A name the target gives
            // something else is let go.
            // The table's columns that own the sequence or take values from it, under the new name.
            let users: Vec<String> = current
                .objects
                .values()
                .filter(|c| c.kind == Some(Kind::Column) && c.owner.as_deref() == Some(old_table.as_str()) && (c.deps.contains(&o.id) || o.goes_with.as_deref() == Some(c.id.as_str())))
                .map(|c| c.id.replacen(&format!("column {old_rel}."), &format!("column {new_rel}."), 1))
                .collect();
            // How surely the target's object is this one: an index on the table; a sequence the column
            // that owned it still draws from, else one another column of the table draws from, else
            // one a column names. The name that holds it more surely wins.
            let owner = o.goes_with.as_ref().map(|c| c.replacen(&format!("column {old_rel}."), &format!("column {new_rel}."), 1));
            let hold = |t: &Object| -> u8 {
                if t.kind != o.kind {
                    return 0;
                }
                match o.kind {
                    Some(Kind::Index) => u8::from(t.owner.as_deref() == Some(new_table.as_str())),
                    // A column draws from it where it owns it or its default calls nextval on it; the
                    // column that owned it drawing outranks another, and either a mere reference.
                    Some(Kind::Sequence) => users
                        .iter()
                        .map(|u| {
                            let column = target.objects.get(u);
                            let refers = column.is_some_and(|c| c.deps.contains(&t.id));
                            let draws = t.goes_with.as_deref() == Some(u.as_str()) || (refers && column.is_some_and(|c| draws_from(&c.def, &t.id)));
                            match (draws, refers) {
                                (true, _) if owner.as_deref() == Some(u.as_str()) => 4,
                                (true, _) => 2,
                                (false, true) => 1,
                                _ => 0,
                            }
                        })
                        .max()
                        .unwrap_or(0),
                    _ => 1,
                }
            };
            let (kept, there) = (target.objects.get(&o.id).map_or(0, hold), target.objects.get(&format!("{word} {at}.{wanted}")).map_or(0, hold));
            if made == unquoted(&name) || there == 0 || kept >= there {
                continue;
            }
            out.push(match o.kind {
                Some(Kind::Constraint) => format!("alter table {at} rename constraint {name} to {wanted}"),
                Some(Kind::Index) => format!("alter index {rest} rename to {wanted}"),
                _ => format!("alter sequence {rest} rename to {wanted}"),
            });
        }
        // Each identity's sequence, which Postgres names after the table and keeps through its
        // rename, where the target's is named after the new one. A partition's identity is its
        // parent's, with no sequence of its own.
        let (schema, _) = last(old_rel);
        for o in current.objects.values().filter(|o| o.kind == Some(Kind::Column) && o.owner.as_deref() == Some(old_table.as_str()) && parse_column(&o.def).identity.is_some() && !o.extra.iter().any(|l| l == "partition")) {
            let Some(column) = o.id.strip_prefix(&format!("column {old_rel}.")) else { continue };
            let Some(t) = target.objects.get(&format!("column {new_rel}.{column}")).filter(|t| parse_column(&t.def).identity.is_some()) else { continue };
            let column = column.strip_prefix('"').and_then(|c| c.strip_suffix('"')).map(|c| c.replace("\"\"", "\"")).unwrap_or_else(|| column.to_string());
            let chosen = |table: &str| format!("{schema}.{}", declared::quote_ident(&declared::object_name(&unquoted(table), Some(&column), "seq")));
            let actual = |o: &Object| o.extra.iter().find_map(|l| l.strip_prefix(IDENTITY_SEQUENCE_IS)).map(String::from).or_else(|| identity_sequence(o));
            let (was, now) = (actual(o).unwrap_or_else(|| chosen(old)), actual(t).unwrap_or_else(|| chosen(new)));
            if was != now {
                out.push(format!("alter sequence {was} rename to {}", last(&now).1));
            }
        }
    }
    out
}

/// Whether a column's definition calls `nextval` on the sequence `sequence` (its id), named as the
/// definition names it: whole, or without its schema.
fn draws_from(def: &str, sequence: &str) -> bool {
    static NEXTVAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"nextval\('((?:[^']|'')+)'").expect("a valid pattern"));
    let Some(name) = sequence.strip_prefix("sequence ") else { return false };
    let (schema, last) = split_last(name);
    NEXTVAL.captures_iter(def).any(|c| {
        // The argument is a string literal, a quote in it written twice.
        let name = c[1].replace("''", "'");
        let (s, l) = split_last(&name);
        unquoted(l) == unquoted(last) && (s.is_empty() || unquoted(s) == unquoted(schema))
    })
}

/// What a partitioned table's index's definition goes on with where some partition has no index
/// attached to it, followed by the partitions it is made after.
pub(crate) const PARTITIONED_INVALID: &str = "\n(invalid)";

/// What precedes the name of an identity's sequence where it isn't the one Postgres would choose.
const IDENTITY_SEQUENCE: &str = "identity sequence ";

/// What precedes the name of an identity's sequence, whichever it is: what a table's rename renames.
const IDENTITY_SEQUENCE_IS: &str = "sequence of the identity ";

/// The name of an identity column's sequence, where Postgres wouldn't have chosen it.
fn identity_sequence(o: &Object) -> Option<String> {
    o.extra.iter().find_map(|l| l.strip_prefix(IDENTITY_SEQUENCE)).map(String::from)
}

/// A column definition, or an identity, with its sequence's name among the identity's options.
fn named_identity(def: &str, sequence: &str) -> String {
    if def.contains(" as identity (") {
        def.replacen(" as identity (", &format!(" as identity (sequence name {sequence} "), 1)
    } else {
        def.replacen(" as identity", &format!(" as identity (sequence name {sequence})"), 1)
    }
}

/// The name of a column's not null (Postgres 18).
fn not_null_name(o: &Object) -> Option<String> {
    o.extra.iter().find_map(|l| l.strip_prefix("not null name ")).map(String::from)
}

fn name_not_null(def: String, name: Option<&str>) -> String {
    if let Some(name) = name {
        for suffix in [" not null", " not null no inherit"] {
            if let Some(head) = def.strip_suffix(suffix) {
                return format!("{head} constraint {name}{suffix}");
            }
        }
    }
    def
}

/// A name of Postgres's form that the target SQL explicitly asks for.
const REQUESTED_NOT_NULL: &str = "declared not null";

/// A rewind is local to this server. Restore the exact names on the retained history:
/// the next migration may refer to any of them, even one that looks generated. For a
/// hotfix undo, only restore the names on columns the hotfix named.
#[cfg(feature = "cli")]
pub(crate) fn replay_names(schema: &mut Schema, hotfix: Option<&Schema>) {
    let not_nulls = schema.objects.values().filter_map(|o| {
        let nn = not_null_name(o).filter(|n| made_not_null(n))?;
        if let Some(current) = hotfix {
            let now = current.objects.get(&o.id)?;
            if made_not_null(&not_null_name(now)?) && !now.extra.iter().any(|s| s == REQUESTED_NOT_NULL) {
                return None;
            }
        }
        Some((o.owner.clone()?, unquoted(&nn)))
    }).collect();
    declared::apply(schema, &declared::Declared { not_nulls, ..Default::default() });
}

#[cfg(feature = "cli")]
pub(crate) fn common_history(schema: &mut Schema, common: bool) {
    for o in schema.objects.values_mut().filter(|o| o.extra.iter().any(|s| s.starts_with("attribute "))) {
        if common {
            o.extra.push("rewind".into());
        } else {
            o.extra.retain(|s| s != "rewind");
        }
    }
}

/// The names that the portable fingerprint omits but this target requires.
#[cfg(feature = "cli")]
pub(crate) fn requested_names(schema: &Schema) -> BTreeMap<String, String> {
    schema.objects.values().filter(|o| o.extra.iter().any(|s| s == REQUESTED_NOT_NULL))
        .filter_map(|o| Some((o.id.clone(), not_null_name(o)?))).collect()
}

#[cfg(feature = "cli")]
pub(crate) async fn column_names(db: &mut Db) -> Result<BTreeMap<String, String>, Error> {
    let rows = db.rows(&format!("select format('column %I.%I.%I', n.nspname, c.relname, a.attname) as id, format('%I', nn.conname) as name
        from pg_constraint nn join pg_class c on c.oid = nn.conrelid join pg_namespace n on n.oid = c.relnamespace
        join pg_attribute a on a.attrelid = c.oid and a.attnum = nn.conkey[1] where nn.contype = 'n' and {} and {} and {}",
        crate::catalog::pg_user_ns("n.nspname"), pg_not_history("c"), project_relation("c", "n"))).await?;
    Ok(rows.iter().map(|r| (r.text("id").to_string(), r.text("name").to_string())).collect())
}

#[cfg(feature = "cli")]
pub(crate) async fn has_names(db: &mut Db, names: &BTreeMap<String, String>) -> Result<bool, Error> {
    if names.is_empty() {
        return Ok(true);
    }
    let current = column_names(db).await?;
    Ok(names.iter().all(|(id, name)| current.get(id) == Some(name)))
}

/// A typed or inherited column can own a not null without owning its type.
fn local_not_null(from: &Object, to: &Object, table: &str, column: &str) -> Option<String> {
    if !to.extra.iter().any(|s| s == REQUESTED_NOT_NULL) {
        return None;
    }
    let wanted = not_null_name(to)?;
    match not_null_name(from) {
        None => Some(format!("alter table {table} add constraint {wanted} not null {column}")),
        Some(was) if was != wanted => Some(format!("alter table {table} rename constraint {was} to {wanted}")),
        _ => None,
    }
}

/// Each table's indexes by name, each table as `schema.table` (quoted where it must be), the ones a
/// constraint or a partition's parent made included: what no object of the schema shows.
pub async fn index_names(db: &mut Db) -> Result<BTreeMap<String, BTreeSet<String>>, Error> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let rows = db
        .rows(&format!(
            "select format('%I.%I', tn.nspname, t.relname) as rel, c.relname as name from pg_index i join pg_class c on c.oid = i.indexrelid join pg_class t on t.oid = i.indrelid join pg_namespace tn on tn.oid = t.relnamespace where {}",
            crate::catalog::pg_user_ns("tn.nspname")
        ))
        .await?;
    for r in rows {
        out.entry(r.text("rel").to_string()).or_default().insert(r.text("name").to_string());
    }
    Ok(out)
}

/// After the tables `renamed` names were renamed on `db` (each its old name, its new name and its
/// new id), the statements that rename the indexes of each named after its old name, where the
/// target (whose indexes `target` lists) names them after its new one: those no object of the
/// schema is, as a partition's, which its table's key made.
pub async fn inherited_renames(db: &mut Db, target: &BTreeMap<String, BTreeSet<String>>, renamed: &[(String, String, String)]) -> Result<Vec<String>, Error> {
    let now = index_names(db).await?;
    let quote = |name: &str| if regex::Regex::new(r"^[a-z_][a-z0-9_$]*$").unwrap().is_match(name) { name.to_string() } else { format!("\"{}\"", name.replace('"', "\"\"")) };
    let mut out = Vec::new();
    for (old, new, id) in renamed {
        let rel = id.strip_prefix("table ").unwrap_or(id);
        let (Some(have), Some(want)) = (now.get(rel), target.get(rel)) else { continue };
        let schema = split_last(rel).0;
        for name in have.iter().filter(|n| !want.contains(*n)) {
            let wanted = renamed_name(name, old, new);
            if wanted != *name && want.contains(&wanted) && !have.contains(&wanted) {
                out.push(format!("alter index {schema}.{} rename to {}", quote(name), quote(&wanted)));
            }
        }
    }
    Ok(out)
}

/// The statements that move the tables `moved` names, its new schemas first: run on the database
/// `from` was read from, ahead of the plan read from it afterwards, which opens with them.
pub fn moves(from: &Schema, to: &Schema) -> Vec<String> {
    let mut out = Vec::new();
    for (old, new) in moved(from, to) {
        let Some((schema, _)) = split_name(&new) else { continue };
        let create = format!("create schema {schema}");
        if !from.objects.contains_key(&format!("schema {schema}")) && !out.contains(&create) {
            out.push(create);
        }
        out.push(format!("alter table {old} set schema {schema}"));
    }
    out
}

/// The privileges an object grants others than its owner, beside those it grants by default, as
/// SQL that gives JSON: `acl` is its ACL column, `kind` its `acldefault` letter, `owner` its owner.
/// A third list holds what its owner's default privileges grant such an object as it is made
/// (`alter default privileges`, in `schema` where one is given, else anywhere), which a plan that
/// makes it doesn't grant again: a platform's (Supabase's grant every new table to its API's roles).
fn acl(acl: &str, kind: char, owner: &str) -> String {
    acl_in(acl, kind, owner, None)
}

fn acl_in(acl: &str, kind: char, owner: &str, schema: Option<&str>) -> String {
    let explode = |of: &str| {
        format!(
            "(select json_agg(json_build_object('grantee', case when x.grantee = 0 then 'public' else quote_ident(pg_get_userbyid(x.grantee)) end, 'privilege', x.privilege_type, 'grantable', x.is_grantable))
               from aclexplode({of}) x where x.grantee <> {owner})"
        )
    };
    let object = match kind {
        'r' => "r",
        's' => "S",
        'f' => "f",
        'n' => "n",
        'T' => "T",
        _ => "",
    };
    let implied = format!(
        "(select json_agg(json_build_object('grantee', case when x.grantee = 0 then 'public' else quote_ident(pg_get_userbyid(x.grantee)) end, 'privilege', x.privilege_type, 'grantable', x.is_grantable))
           from pg_default_acl d, aclexplode(d.defaclacl) x where d.defaclrole = {owner} and d.defaclobjtype = '{object}' and d.defaclnamespace in (0, {}) and x.grantee <> {owner})",
        schema.unwrap_or("0")
    );
    // What the owner has taken from itself, and how a statement names it: the role the plan runs
    // as, where it owns the object, as `current_user`.
    let lacks = format!(
        "(select json_agg(d.privilege_type order by d.privilege_type) from aclexplode(acldefault('{kind}', {owner})) d
           where d.grantee = {owner} and not exists (select 1 from aclexplode(coalesce({acl}, acldefault('{kind}', {owner}))) x where x.grantee = {owner} and x.privilege_type = d.privilege_type))"
    );
    let spelled = format!("case when {owner} = {} then 'current_user' else quote_ident(pg_get_userbyid({owner})) end", crate::catalog::runner());
    format!("format('%s', json_build_array({}, {}, {implied}, {lacks}, {spelled}))", explode(&format!("coalesce({acl}, acldefault('{kind}', {owner}))")), explode(&format!("acldefault('{kind}', {owner})")))
}

/// One object per privilege the object `name` (`on` says what it is: `table`, `function`, …)
/// grants beyond those it has by default, and one per default privilege it has revoked: a new
/// object has its defaults, which the plan revokes where the target has. `privileges` is `acl`'s.
fn grants(s: &mut Schema, privileges: &str, name: &str, id: &str, on: &str) {
    grants_of(s, privileges, name, Some(id), on);
}

/// As `grants`, on an object `id` names where the schema has one: what no object stands for
/// (plpgsql's language) has its grants on their own.
fn grants_of(s: &mut Schema, privileges: &str, name: &str, id: Option<&str>, on: &str) {
    let parts: Vec<serde_json::Value> = serde_json::from_str(privileges).unwrap_or_default();
    // What the owner has taken from itself, revoked after the object is made or its owner set.
    let owner = parts.get(4).and_then(|v| v.as_str()).unwrap_or("current_user").to_string();
    for privilege in parts.get(3).and_then(|v| v.as_array()).cloned().unwrap_or_default().iter().filter_map(|p| p.as_str()) {
        s.add(Object {
            id: format!("revoke {privilege} on {name} from its owner"),
            kind: Some(Kind::Grant),
            owner: id.map(String::from),
            def: String::new(),
            create: vec![format!("revoke {} on {on} {name} from {owner}", privilege.to_lowercase())],
            drop: vec![format!("grant {} on {on} {name} to {owner}", privilege.to_lowercase())],
            deps: id.map(|id| format!("owner {id}")).into_iter().collect(),
            ..Object::default()
        });
    }
    let lists: Vec<Option<Vec<serde_json::Value>>> = parts.iter().take(3).map(|v| serde_json::from_value(v.clone()).ok()).collect();
    let (have, default) = (lists.first().cloned().flatten().unwrap_or_default(), lists.get(1).cloned().flatten().unwrap_or_default());
    let key = |g: &serde_json::Value| (g["grantee"].as_str().unwrap_or_default().to_string(), g["privilege"].as_str().unwrap_or_default().to_string(), g["grantable"].as_bool().unwrap_or(false));
    let (have, default): (BTreeSet<_>, BTreeSet<_>) = (have.iter().map(key).collect(), default.iter().map(key).collect());
    // What the owner's default privileges grant it as it is made: made with it, never granted again.
    let implied: BTreeSet<_> = lists.get(2).cloned().flatten().unwrap_or_default().iter().map(key).collect();
    let grant = |grantee: &str, privilege: &str, grantable: bool| format!("grant {} on {on} {name} to {grantee}{}", privilege.to_lowercase(), if grantable { " with grant option" } else { "" });
    let revoke = |grantee: &str, privilege: &str| format!("revoke {} on {on} {name} from {grantee}", privilege.to_lowercase());
    // The default privileges that give it a privilege as it is made, by the ids they are read
    // under: its owner's, everywhere and in its schema. One the plan makes is there only after
    // the objects it makes, which it gives nothing.
    let class = match on {
        "table" => Some("tables"),
        "sequence" => Some("sequences"),
        "function" | "procedure" => Some("functions"),
        "type" | "domain" => Some("types"),
        "schema" => Some("schemas"),
        _ => None,
    };
    let role = if owner == "current_user" { String::new() } else { format!("for role {owner} ") };
    let schema = if on == "schema" { None } else { schema_of(name) };
    let giving = |grantee: &str, privilege: &str| -> BTreeSet<String> {
        let Some(class) = class else { return BTreeSet::new() };
        let tail = format!("grant {} on {class} to {grantee}", privilege.to_lowercase());
        let mut out = BTreeSet::from([format!("default privileges {role}{tail}")]);
        if let Some(schema) = schema {
            out.insert(format!("default privileges {role}in schema {schema} {tail}"));
        }
        out
    };
    for (grantee, privilege, grantable) in have.difference(&default) {
        let inline = implied.contains(&(grantee.clone(), privilege.clone(), *grantable));
        s.add(Object {
            id: format!("grant {privilege} on {name} to {grantee}"),
            kind: Some(Kind::Grant),
            owner: id.map(String::from),
            def: grantable.to_string(),
            create: vec![grant(grantee, privilege, *grantable)],
            drop: vec![revoke(grantee, privilege)],
            inline,
            after: if inline { giving(grantee, privilege) } else { BTreeSet::new() },
            ..Object::default()
        });
    }
    // What the owner's default privileges grant it as it is made, and it doesn't have: revoked
    // after it is made, which an object already there has no need of. One it has with or without
    // grant option is no such privilege.
    let holds = |set: &BTreeSet<(String, String, bool)>, g: &(String, String, bool)| set.iter().any(|h| h.0 == g.0 && h.1 == g.1);
    for (grantee, privilege, grantable) in implied.iter().filter(|g| !holds(&have, g) && !holds(&default, g)) {
        s.add(Object {
            id: format!("revoke {privilege} on {name} from {grantee}"),
            kind: Some(Kind::Grant),
            owner: id.map(String::from),
            def: grantable.to_string(),
            create: vec![revoke(grantee, privilege)],
            drop: vec![grant(grantee, privilege, *grantable)],
            extra: vec![super::AS_MADE.to_string()],
            after: giving(grantee, privilege),
            ..Object::default()
        });
    }
    // What they grant it with grant option, which it has without: the option revoked after it is
    // made, leaving the privilege.
    for (grantee, privilege, _) in implied.iter().filter(|g| g.2 && have.contains(&(g.0.clone(), g.1.clone(), false)) && !have.contains(*g)) {
        s.add(Object {
            id: format!("revoke grant option for {privilege} on {name} from {grantee}"),
            kind: Some(Kind::Grant),
            owner: id.map(String::from),
            def: true.to_string(),
            create: vec![format!("revoke grant option for {} on {on} {name} from {grantee}", privilege.to_lowercase())],
            drop: vec![grant(grantee, privilege, true)],
            extra: vec![super::AS_MADE.to_string()],
            after: giving(grantee, privilege),
            ..Object::default()
        });
    }
    for (grantee, privilege, grantable) in default.difference(&have) {
        s.add(Object {
            id: format!("revoke {privilege} on {name} from {grantee}"),
            kind: Some(Kind::Grant),
            owner: id.map(String::from),
            def: grantable.to_string(),
            create: vec![revoke(grantee, privilege)],
            drop: vec![grant(grantee, privilege, *grantable)],
            ..Object::default()
        });
    }
}

/// The schema a qualified name as written (`public.t`, `"a.b".f(public.t)`) is in: what precedes
/// its first dot outside quotes.
fn schema_of(name: &str) -> Option<&str> {
    let mut quoted = false;
    for (k, c) in name.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '.' if !quoted => return Some(&name[..k]),
            '(' if !quoted => return None,
            _ => {}
        }
    }
    None
}

/// One object per privilege a column grants of its own (`grant select (email) on table users to
/// anon`), which a column has none of by default. `privileges` is `acl`'s, `table` the column's
/// table and `id` the column's.
fn column_grants(s: &mut Schema, privileges: &str, table: &str, column: &str, id: &str) {
    let parts: Vec<serde_json::Value> = serde_json::from_str(privileges).unwrap_or_default();
    for g in parts.first().and_then(|v| v.as_array()).cloned().unwrap_or_default() {
        let (grantee, privilege, grantable) = (g["grantee"].as_str().unwrap_or_default(), g["privilege"].as_str().unwrap_or_default().to_lowercase(), g["grantable"].as_bool().unwrap_or(false));
        s.add(Object {
            id: format!("grant {privilege} ({column}) on {table} to {grantee}"),
            kind: Some(Kind::Grant),
            owner: Some(id.to_string()),
            def: grantable.to_string(),
            create: vec![format!("grant {privilege} ({column}) on table {table} to {grantee}{}", if grantable { " with grant option" } else { "" })],
            drop: vec![format!("revoke {privilege} ({column}) on table {table} from {grantee}")],
            ..Object::default()
        });
    }
}

/// SQL giving an options array (`fdwoptions`, `srvoptions`) as JSON pairs of a name and a value.
fn option_pairs(column: &str) -> String {
    format!("format('%s', coalesce((select json_agg(json_build_array(split_part(o, '=', 1), substr(o, strpos(o, '=') + 1)) order by o) from unnest({column}) o), '[]'::json))")
}

/// Options as a `create` statement writes them: ` options (debug 'true')`, or nothing.
fn options_clause(options: &[(String, String)]) -> String {
    if options.is_empty() {
        return String::new();
    }
    format!(" options ({})", options.iter().map(|(k, v)| format!("{} {}", declared::quote_ident(k), literal(v))).collect::<Vec<_>>().join(", "))
}

/// The `options (…)` clause of an `alter` that takes options `from` has to those `to` has.
fn options_change(from: &[(String, String)], to: &[(String, String)]) -> Option<String> {
    let mut out = Vec::new();
    for (k, v) in to {
        match from.iter().find(|(a, _)| a == k) {
            Some((_, w)) if w == v => {}
            Some(_) => out.push(format!("set {} {}", declared::quote_ident(k), literal(v))),
            None => out.push(format!("add {} {}", declared::quote_ident(k), literal(v))),
        }
    }
    for (k, _) in from.iter().filter(|(a, _)| !to.iter().any(|(b, _)| b == a)) {
        out.push(format!("drop {}", declared::quote_ident(k)));
    }
    (!out.is_empty()).then(|| format!("options ({})", out.join(", ")))
}

/// A name as written (`public."t.x"`) split before its last part: what qualifies it (empty where
/// nothing does) and the last part, each as written. A dot inside quotes separates nothing.
pub(crate) fn split_last(name: &str) -> (&str, &str) {
    let at = name.len() - crate::sql::last_written(name).len();
    (name[..at].strip_suffix('.').unwrap_or(&name[..at]), &name[at..])
}

/// A name as written (`"c x"`, `k`) and the text after it, past one space.
/// The qualified name `text` opens with, as `format('%I.%I')` writes it, and what follows its space.
fn split_qualified(text: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    let at = text.char_indices().find(|(_, c)| {
        if *c == '"' {
            quoted = !quoted;
        }
        !quoted && *c == ' '
    })?;
    Some((&text[..at.0], &text[at.0 + 1..]))
}

fn name_first(text: &str) -> Option<(&str, &str)> {
    let end = if text.starts_with('"') {
        let mut chars = text.char_indices().skip(1).peekable();
        let mut end = None;
        while let Some((k, ch)) = chars.next() {
            if ch == '"' {
                if chars.peek().is_some_and(|(_, c)| *c == '"') {
                    chars.next();
                } else {
                    end = Some(k + 1);
                    break;
                }
            }
        }
        end?
    } else {
        text.find(' ')?
    };
    Some((&text[..end], text[end..].strip_prefix(' ')?))
}

/// A publication's objects one by one, as its alterer writes them: `table only public.t (a, b)`.
fn publication_items(objects: &str) -> Vec<String> {
    let (mut out, mut item, mut depth, mut quoted, mut string) = (Vec::new(), String::new(), 0, false, false);
    for ch in objects.chars().chain([',']) {
        match ch {
            '\'' if !quoted => string = !string,
            _ if string => {}
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                out.push(std::mem::take(&mut item).trim().to_string());
                continue;
            }
            _ => {}
        }
        item.push(ch);
    }
    out.into_iter().filter(|i| !i.is_empty()).collect()
}

/// A publication's objects as `drop` names them: each table without its column list and row
/// filter, which Postgres's grammar refuses there.
fn without_lists(objects: &str) -> String {
    let (mut out, mut item, mut depth, mut quoted) = (Vec::new(), String::new(), 0, false);
    for ch in objects.chars().chain([',']) {
        match ch {
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            ',' if !quoted && depth == 0 => {
                out.push(std::mem::take(&mut item));
                continue;
            }
            _ => {}
        }
        item.push(ch);
    }
    out.iter()
        .map(|item| {
            let item = item.trim();
            if !item.starts_with("table ") {
                return item.to_string();
            }
            let mut quoted = false;
            let cut = item.char_indices().find(|(k, ch)| {
                if *ch == '"' {
                    quoted = !quoted;
                }
                !quoted && (item[*k..].starts_with(" (") || item[*k..].starts_with(" where "))
            });
            cut.map(|(k, _)| item[..k].to_string()).unwrap_or_else(|| item.to_string())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The parents a table keeps that it leaves and takes again to have them in the target's order:
/// a parent taken is appended to those it has, so those the target lists after one it takes go.
fn parents_again(had: &[String], has: &[String]) -> Vec<String> {
    let kept: Vec<&String> = had.iter().filter(|p| has.contains(p)).collect();
    let in_order = kept.iter().zip(has).take_while(|(a, b)| **a == *b).count();
    kept[in_order..].iter().map(|p| (*p).clone()).collect()
}

/// The names in a list `format('%I.%I')` wrote, each joined by a comma and a space.
fn names_in(list: &str) -> Vec<String> {
    let (mut out, mut item, mut quoted) = (Vec::new(), String::new(), false);
    for ch in list.chars() {
        match ch {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                out.push(std::mem::take(&mut item).trim().to_string());
                continue;
            }
            _ => {}
        }
        item.push(ch);
    }
    out.push(item.trim().to_string());
    out.into_iter().filter(|n| !n.is_empty()).collect()
}

/// A `do` block of `body`, quoted by a dollar tag the body doesn't hold.
fn dollar_block(body: &str) -> String {
    let tag = (0..).map(|n| if n == 0 { "$reylo$".to_string() } else { format!("$reylo{n}$") }).find(|t| !body.contains(t.as_str())).unwrap_or_default();
    format!("do {tag} {body} {tag}")
}

/// The columns the sequence `s` (SQL that gives it as a `regclass`) gives values to, each as its
/// table (`rel`) and name (`attname`), whether it holds them as they are (`plain`): an identity, an
/// integer column the sequence is owned by, or one whose default is it alone. A domain whose
/// default calls it is a row that isn't.
pub(crate) fn sequence_columns(s: &str) -> String {
    let integer = "a.atttypid in ('int2'::regtype, 'int4'::regtype, 'int8'::regtype)";
    format!(
        "select d.refobjid::regclass as rel, a.attname, {integer} as plain from pg_depend d join pg_attribute a on a.attrelid = d.refobjid and a.attnum = d.refobjsubid \
        where d.classid = 'pg_class'::regclass and d.objid = {s} and d.refclassid = 'pg_class'::regclass and d.deptype in ('a', 'i') \
        union all select ad.adrelid::regclass, a.attname, {integer} and r.relkind in ('r', 'p') and pg_get_expr(ad.adbin, ad.adrelid) = format('nextval(%L::regclass)', {s}::text) \
        from pg_depend d join pg_attrdef ad on ad.oid = d.objid join pg_attribute a on a.attrelid = ad.adrelid and a.attnum = ad.adnum join pg_class r on r.oid = ad.adrelid \
        where d.classid = 'pg_attrdef'::regclass and d.refclassid = 'pg_class'::regclass and d.refobjid = {s} \
        union all select null, null, false from pg_depend d where d.classid = 'pg_type'::regclass and d.refclassid = 'pg_class'::regclass and d.refobjid = {s}"
    )
}

/// What precedes the expression that gives the sequence in the first block of `moved_to_start`, and
/// what follows it, by which a file's hazards find the block and the sequence it reads for.
pub(crate) const SEQUENCE_READ: (&str, &str) = ("do $reylo$ declare s regclass := ", "; goal numeric := ");

/// Whether a sequence's start moved from `was` to `is` in the direction it counts.
fn ahead(was: &str, is: &str, descending: bool) -> bool {
    match (was.parse::<i128>(), is.parse::<i128>()) {
        (Ok(a), Ok(b)) => if descending { b < a } else { b > a },
        _ => false,
    }
}

/// A sequence moved forward to a `start` it hasn't reached, and past every value of each column it
/// gives values to, but never back, which would give again a value it gave: two blocks, the first
/// before the alter of the sequence and the second after it. The first reads the columns, each
/// table locked against writes (not reads) until the migration commits, so that no row written
/// after it is passed over (a table the role may not lock leaves the sequence where it is), and
/// keeps where the sequence is to go for the second (a setting of the
/// transaction); the second, under the alter's lock, which holds back every `nextval`, reads where
/// the sequence stands and restarts it there, which a failed migration undoes. It moves only where
/// each column holds the sequence's values as they are: an identity, an integer column it is owned
/// by, or one whose default is it alone. Where one makes something else of them (`'INV-' ||
/// nextval(…)`, a view's default, a domain's), where its rows are isn't known, and it stays where it
/// is. A value past the rows outside the new bounds, `low` to `high`, is passed over, as rows there
/// can't be got past.
///
/// On Aurora DSQL, which has no table locks, no exception blocks and no setting of Reylo's own, and
/// runs each statement alone, it is one block after the alter: it reads the columns and moves the
/// sequence with `setval`.
fn moved_to_start(sequence: &str, start: &str, increment: &str, low: &str, high: &str, dsql: bool) -> (Option<String>, String) {
    let (edge, past, beyond) = if increment.starts_with('-') { ("min", "- 1", "<") } else { ("max", "+ 1", ">") };
    let columns = sequence_columns("s");
    if dsql {
        return (
            None,
            dollar_block(&format!(
                "declare s regclass := {sequence}; goal numeric := {start}; reach numeric; stands numeric; c record; \
                begin for c in {columns} loop if not c.plain then return; end if; \
                execute format('select {edge}(%I)::numeric {past} from %s', c.attname, c.rel) into reach; \
                if reach {beyond} goal and reach between {low} and {high} then goal := reach; end if; end loop; \
                execute format('select case when is_called then last_value::numeric + ({increment}) else last_value end from %s', s) into stands; \
                if goal {beyond} stands then perform setval(s, goal::bigint, false); end if; end"
            )),
        );
    }
    let first = dollar_block(&format!(
        "declare s regclass := {sequence}; goal numeric := {start}; reach numeric; c record; \
        begin for c in {columns} loop if not c.plain then return; end if; \
        begin execute format('lock table %s in share mode', c.rel); exception when insufficient_privilege then return; end; execute format('select {edge}(%I)::numeric {past} from %s', c.attname, c.rel) into reach; \
        if reach {beyond} goal and reach between {low} and {high} then goal := reach; end if; end loop; \
        perform set_config('reylo.sequence_goal', goal::text, true); end"
    ));
    let second = dollar_block(&format!(
        "declare s regclass := {sequence}; goal numeric := nullif(current_setting('reylo.sequence_goal', true), '')::numeric; stands numeric; \
        begin perform set_config('reylo.sequence_goal', '', true); if goal is null then return; end if; \
        execute format('select case when is_called then last_value::numeric + ({increment}) else last_value end from %s', s) into stands; \
        if goal {beyond} stands then execute format('alter sequence %s restart with %s', s, goal); end if; end"
    ));
    (Some(first), second)
}

/// Whether `name`, a not null's as a line of the catalog writes it, has the form Postgres gives
/// the not nulls it makes ([`crate::catalog::MADE_NOT_NULL`]), which is no part of the schema.
fn made_not_null(name: &str) -> bool {
    crate::catalog::made_not_null(&unquoted(name))
}

/// The name Postgres gives a not null it makes on a table's column, the column's name and its own as
/// Postgres holds them.
fn default_not_null(table: &str, column: &str) -> String {
    not_null_named(table, column, "not_null")
}

/// The name Postgres makes of a table's name, a column's and `label` (`not_null`, or `not_null1` where
/// that was taken).
fn not_null_named(table: &str, column: &str, label: &str) -> String {
    declared::object_name(&unquoted(split_last(table).1), Some(column), label)
}

/// Whether `after`, a name as a line of the catalog writes it, is what a table's rename from `old` to
/// `new` makes of `before`, under the same schema where either has one.
pub fn renamed_as(before: &str, after: &str, old: &str, new: &str) -> bool {
    let ((a_schema, a), (b_schema, b)) = (split_last(before), split_last(after));
    a_schema == b_schema && renamed_name(a, old, new) == unquoted(b)
}

/// What `name`, of something on a table renamed from `old` to `new`, is to be called after it, as
/// Postgres holds names: one Postgres made from the table's name (`users_pkey`, `users_email_key`,
/// `users_id_seq`, `users_email_key1`) is made again from the new name as Postgres makes it, and
/// any other has the old name's words in it swapped for the new.
fn renamed_name(name: &str, old: &str, new: &str) -> String {
    let (name, old, new) = (unquoted(name), unquoted(old), unquoted(new));
    // The old name as it stands in `name`: whole, or shortened where Postgres shortened it.
    for cut in (1..=old.len()).rev().filter(|&n| old.is_char_boundary(n)) {
        let Some(rest) = name.strip_prefix(&old[..cut]).and_then(|r| r.strip_prefix('_')) else { continue };
        let end = rest.len() - rest.bytes().rev().take_while(u8::is_ascii_digit).count();
        let word = &rest[..end];
        for label in ["not_null", "pkey", "fkey", "check", "excl", "idx", "seq", "key"] {
            let columns = if word == label { Some(None) } else { word.strip_suffix(label).and_then(|c| c.strip_suffix('_')).map(Some) };
            let Some(columns) = columns else { continue };
            let numbered = &rest[end - label.len()..];
            if declared::object_name(&old, columns, numbered) == name {
                return declared::object_name(&new, columns, numbered);
            }
        }
    }
    crate::diff::swap_name(&name, &old, &new)
}

/// A name as Postgres holds it, from how it is written: a quoted one without its quotes.
fn unquoted(name: &str) -> String {
    match name.strip_prefix('"').and_then(|n| n.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => name.to_string(),
    }
}

/// What a composite type and each of its attributes carry: the columns of the type, which a change
/// of them moves.
const USED_BY: &str = "used by ";

/// A domain as a type it is over carries it: its name, create, grants and comment, and columns.
fn domain_line(s: &Schema, d: &Object, users: &dyn Fn(&Schema, &str) -> Vec<String>) -> String {
    let metadata: Vec<String> = s.objects.values().filter(|o| matches!(o.kind, Some(Kind::Grant | Kind::Comment)) && o.owner.as_deref() == Some(d.id.as_str())).flat_map(|o| o.create.iter().cloned()).collect();
    let fields = [vec![d.id.trim_start_matches("type ").to_string(), d.create.join(";\n"), metadata.join(";\n")], users(s, &d.id)].concat();
    format!("{DOMAIN}{}", fields.join(SEP))
}

/// A composite type's attribute as an enum or a domain carries it: the type, the attribute, its
/// type as written, and the type's columns.
fn attribute_line(s: &Schema, a: &Object, users: &dyn Fn(&Schema, &str) -> Vec<String>) -> Option<String> {
    let owner = a.owner.as_deref()?;
    let attribute = crate::sql::last_written(a.id.strip_prefix("column ")?);
    let fields = [vec![owner.trim_start_matches("type ").to_string(), attribute, parse_column(&a.def).ty], users(s, owner)].concat();
    Some(format!("{ATTRIBUTE}{}", fields.join(SEP)))
}

/// What a domain carries: its columns, which a change of its base type moves.
const COLUMNS_OF: &str = "columns of ";

/// A composite type's attribute, as the type carries it: its name and definition.
const MEMBER: &str = "member ";

/// What separates the fields of a line an object carries: no name, definition or statement holds
/// it, since Postgres keeps no NUL in its text.
const SEP: &str = "\0";

/// What an object a change is made around is carried as: `around <id>`, its definition, its drop
/// and its create, each after a `SEP`.
const AROUND: &str = "around ";

/// A statement an enum made again runs after: one of its grants, its owner or its comment.
const AGAIN: &str = "again ";

/// A view's definition that names an enum's labels, carried by the enum.
const USES: &str = "uses ";

/// What an enum carries of what uses it beside its columns: a domain over it (its name, create,
/// grants and comment, and columns), and a composite type's attribute of it (the type, the
/// attribute, and the type's columns), each field after a `SEP`, and a column as its table and its
/// name.
const DOMAIN: &str = "domain of ";
const ATTRIBUTE: &str = "attribute of ";

/// Whether a line an enum carries is one of its columns (its table, name, type and default), not
/// what else it carries.
fn is_column_line(l: &str) -> bool {
    ![AROUND, AGAIN, USES, DOMAIN, ATTRIBUTE, TYPED_TABLE, HELD_COLUMN, GENERATED_COLUMN].iter().any(|p| l.starts_with(p))
}

/// What an enum carries of a generated column of it, which the plan makes again around its change.
const GENERATED_COLUMN: &str = "generated column ";

/// What an enum carries of a column of it a table holds from another (a partition's, a child's):
/// its table, name, type and default, the default its own.
const HELD_COLUMN: &str = "held column ";

/// What an enum a composite type has an attribute of carries for each table made of that type: the
/// table and the type. The table leaves its type around the enum's making again, its column
/// converted as any column, and is of the type again after: a typed table's column changes only
/// with its type's attribute, which takes no conversion through text.
const TYPED_TABLE: &str = "typed table ";

/// A column of a table as the table carries it: its id, what holds it (`own`, `inherited`,
/// `partition`, `typed`), its name and the statement that adds it.
const TABLE_COLUMN: &str = "column of table ";
/// The tables a column a table only inherits comes from, in their order.
const PARENTS: &str = "parents ";
/// The tables a column's table inherits from, in their order.
const TABLE_PARENTS: &str = "parents of its table ";
/// A composite type that tables are made of.
const TYPED_BY: &str = "tables are of it";

/// A table's columns that another holds (a parent's, its partitioned table's, its type's), each its
/// id, name and statement that adds it.
fn held_columns(o: &Object) -> Vec<(String, String, String)> {
    o.extra
        .iter()
        .filter_map(|l| {
            let mut f = l.strip_prefix(TABLE_COLUMN)?.split(SEP);
            let (id, held, name, add) = (f.next()?, f.next()?, f.next()?, f.next()?);
            (held != "own").then(|| (id.to_string(), name.to_string(), add.to_string()))
        })
        .collect()
}

/// Whether a table's change joins it to another table or a type, or takes it out of one.
fn joins_or_leaves(from: &Object, to: &Object) -> (bool, bool) {
    let part = |o: &Object, what: &str| o.extra.iter().find_map(|l| l.strip_prefix(what)).map(String::from);
    let parents = |o: &Object| part(o, "inherits ").map(|p| names_in(&p)).unwrap_or_default();
    let (was, is) = (part(from, "partition of "), part(to, "partition of "));
    let (was_of, is_of) = (part(from, "of "), part(to, "of "));
    let joins = (is.is_some() && was != is) || parents(to).iter().any(|p| !parents(from).contains(p)) || (is_of.is_some() && was_of != is_of);
    let leaves = (was.is_some() && was != is) || parents(from).iter().any(|p| !parents(to).contains(p)) || (was_of.is_some() && was_of != is_of);
    (joins, leaves)
}

/// The columns a table that joins another or a type is to take from it and lacks, each its id and
/// the statement that adds it, before it joins.
fn columns_joined(from: &Object, to: &Object) -> Vec<(String, String)> {
    if !joins_or_leaves(from, to).0 {
        return Vec::new();
    }
    let had: BTreeSet<&str> = from.extra.iter().filter_map(|l| l.strip_prefix(TABLE_COLUMN)?.split(SEP).next()).collect();
    let mut joined: Vec<(String, String)> = held_columns(to).into_iter().filter(|(id, _, _)| !had.contains(id.as_str())).map(|(id, _, add)| (id, add)).collect();
    // A table of a type, which takes no column of its own, adds those it is to have of its own as
    // well as from another here too, once it leaves the type.
    let of = |o: &Object| o.extra.iter().find_map(|l| l.strip_prefix("of ")).map(String::from);
    if of(from).is_some() && of(from) != of(to) {
        joined.extend(to.extra.iter().filter_map(|l| {
            let f: Vec<&str> = l.strip_prefix(TABLE_COLUMN)?.split(SEP).collect();
            let (id, held, add, from_parent) = (*f.first()?, *f.get(1)?, *f.get(3)?, f.get(5).copied().unwrap_or_default());
            (held == "own" && from_parent == "inherited" && !had.contains(id)).then(|| (id.to_string(), add.to_string()))
        }));
    }
    // A generated column after the columns it reads.
    let generated = generated_columns(to);
    joined.sort_by_key(|(id, _)| generated.contains(id));
    joined
}

/// The columns a table that leaves another or a type had from it and is no longer to have, each its
/// id and the statement that drops it, after it leaves: where the other drops its own first, the
/// server has dropped the table's with it.
fn columns_left(from: &Object, to: &Object) -> Vec<(String, String)> {
    if !joins_or_leaves(from, to).1 {
        return Vec::new();
    }
    let name = from.id.strip_prefix("table ").unwrap_or_default();
    let has: BTreeSet<&str> = to.extra.iter().filter_map(|l| l.strip_prefix(TABLE_COLUMN)?.split(SEP).next()).collect();
    // A generated column before the columns it reads.
    let mut left: Vec<(String, String, String)> = held_columns(from).into_iter().filter(|(id, _, _)| !has.contains(id.as_str())).collect();
    // A table made a table of a type drops its own columns it had from another as well here too:
    // the type it then takes refuses a column of its own, and the other held them till now.
    let of = |o: &Object| o.extra.iter().find_map(|l| l.strip_prefix("of ")).map(String::from);
    if of(to).is_some() && of(from) != of(to) {
        left.extend(from.extra.iter().filter_map(|l| {
            let f: Vec<&str> = l.strip_prefix(TABLE_COLUMN)?.split(SEP).collect();
            let (id, held, name, add, from_parent) = (*f.first()?, *f.get(1)?, *f.get(2)?, *f.get(3)?, f.get(5).copied().unwrap_or_default());
            (held == "own" && from_parent == "inherited" && !has.contains(id)).then(|| (id.to_string(), name.to_string(), add.to_string()))
        }));
    }
    let generated = generated_columns(from);
    left.sort_by_key(|(id, _, _)| !generated.contains(id));
    left.into_iter().map(|(id, column, _)| (id, format!("alter table {name} drop column if exists {column}"))).collect()
}

/// The generated columns a table carries, by id.
fn generated_columns(o: &Object) -> BTreeSet<String> {
    o.extra
        .iter()
        .filter_map(|l| {
            let f: Vec<&str> = l.strip_prefix(TABLE_COLUMN)?.split(SEP).collect();
            (f.get(7) == Some(&"generated")).then(|| f[0].to_string())
        })
        .collect()
}

/// A table's own constraint (its id, name and definition), and its copy of another table's (its
/// name and definition).
const OWN_CONSTRAINT: &str = "constraint of table ";
const COPIED_CONSTRAINT: &str = "constraint copied to table ";
/// What a table's copy of another's check calls, by id.
const COPY_READS: &str = "copied check reads ";

/// The constraints a table's joining or leaving another carries across, by the server's rules: one
/// it leaves keeps its copies of the other's as its own, and one it joins takes its own that match
/// the other's for their copies. Each carried, by id, is no change of its own; and the statements
/// that drop the copies a table that leaves is not to keep, after it leaves, and that add the
/// checks a table that joins must have of the other's, which it takes as copies, before it joins.
fn constraints_carried(from: &Object, to: &Object) -> (Vec<String>, Vec<String>, Vec<String>) {
    let (joins, leaves) = joins_or_leaves(from, to);
    let own = |o: &Object| -> Vec<(String, String, String)> {
        o.extra
            .iter()
            .filter_map(|l| {
                let mut f = l.strip_prefix(OWN_CONSTRAINT)?.splitn(3, SEP);
                Some((f.next()?.to_string(), f.next()?.to_string(), f.next()?.to_string()))
            })
            .collect()
    };
    let copies = |o: &Object| -> Vec<(String, String)> { o.extra.iter().filter_map(|l| l.strip_prefix(COPIED_CONSTRAINT)?.split_once(SEP)).map(|(n, d)| (n.to_string(), d.to_string())).collect() };
    let name = from.id.strip_prefix("table ").unwrap_or_default();
    let (mut carried, mut drops) = (Vec::new(), Vec::new());
    if leaves {
        for (copy, def) in copies(from) {
            match own(to).into_iter().find(|(_, n, d)| *n == copy && *d == def) {
                Some((id, _, _)) => carried.push(id),
                None if !copies(to).iter().any(|(n, _)| *n == copy) => drops.push(format!("alter table {name} drop constraint if exists {copy}")),
                None => {}
            }
        }
    }
    let mut adds = Vec::new();
    if joins {
        for (id, n, d) in own(from) {
            if copies(to).iter().any(|(c, def)| *c == n && *def == d) {
                carried.push(id);
            }
        }
        for (copy, def) in copies(to).into_iter().filter(|(_, d)| d.starts_with("CHECK ")) {
            // Validated before it joins, which takes no check it would have to validate later.
            if !own(from).iter().any(|(_, n, d)| *n == copy && *d == def) && !copies(from).iter().any(|(n, d)| *n == copy && *d == def) {
                adds.push(format!("alter table {name} add constraint {copy} {def} not valid"));
                adds.push(format!("alter table {name} validate constraint {copy}"));
            }
        }
    }
    (carried, drops, adds)
}

/// An index of a table, and an index of a partition that is attached to its table's.
const TABLE_INDEX: &str = "index on table ";
const ATTACHED_INDEX: &str = "index under its table's ";

/// The indexes a table attached as a partition is to have under its table's that it lacks, each
/// its id, its statement and whether it is attached by a statement of its own (under an index made
/// on its table alone, which may be made after): made before the attach, which attaches each to
/// its table's index there, where it would otherwise make one of its own under a name it chooses.
fn made_before_attach(from: &Object, to: &Object) -> Vec<(String, String, bool)> {
    let part = |o: &Object, what: &str| o.extra.iter().find_map(|l| l.strip_prefix(what)).map(String::from);
    let attached = part(to, "partition of ").is_some() && part(from, "partition of ") != part(to, "partition of ");
    if !attached {
        return Vec::new();
    }
    let had: BTreeSet<&str> = from.extra.iter().filter_map(|l| l.strip_prefix(TABLE_INDEX)).collect();
    to.extra
        .iter()
        .filter_map(|l| {
            let mut f = l.strip_prefix(ATTACHED_INDEX)?.split(SEP);
            Some((f.next()?, f.next()?, f.next()? == "true"))
        })
        .filter(|(id, _, _)| !had.contains(id))
        .map(|(id, def, by_statement)| (id.to_string(), def.to_string(), by_statement))
        .collect()
}

/// An index's statement, made only where it isn't there already.
fn if_not_exists(def: &str) -> String {
    for head in ["CREATE UNIQUE INDEX ", "CREATE INDEX "] {
        if let Some(rest) = def.strip_prefix(head) {
            return format!("{head}IF NOT EXISTS {rest}");
        }
    }
    def.to_string()
}

/// A column of a table others inherit from.
const INHERITED_FROM: &str = "inherited from";

/// A typed table's column, which is its type's attribute.
const TYPED: &str = "typed";
/// An attribute of a composite type a table is of, which changes on that table too.
const CASCADE: &str = "cascade";

/// The index a primary key or unique constraint keeps its rows in, and that index's storage
/// parameters, which the key's definition writes after its columns (an exclusion constraint's
/// definition has them already).
const NOT_VALID: &str = "constraint not validated";
const INDEX_OF: &str = "index of ";
const INDEX_OPTIONS: &str = "index options ";

/// A key's definition as `pg_get_constraintdef` writes it, with its index's storage parameters
/// after its columns (and an `INCLUDE` list), where `add constraint` takes them.
fn with_index_options(def: &str, options: Option<&str>) -> String {
    let Some(options) = options.filter(|o| !o.is_empty()) else { return def.to_string() };
    let Some(mut end) = def.find('(').and_then(|open| declared::closing(def, open)) else { return def.to_string() };
    if def[end + 1..].starts_with(" INCLUDE (") {
        end = declared::closing(def, end + 10).unwrap_or(end);
    }
    format!("{} WITH ({options}){}", &def[..=end], &def[end + 1..])
}

fn around_line(o: &Object) -> String {
    format!("{AROUND}{}", [o.id.clone(), o.def.replace('\n', " "), o.drop.join("; "), o.create.join("; ")].join(SEP))
}

/// The objects made around a change of `from` to `to` that both have alike, as `(drops, creates)`:
/// what changes of them otherwise is the plan's own.
fn around(from: &Object, to: &Object) -> (Vec<String>, Vec<String>) {
    let lines = |o: &Object| -> BTreeMap<String, (String, String, String)> {
        o.extra
            .iter()
            .filter_map(|l| l.strip_prefix(AROUND))
            .filter_map(|l| {
                let mut parts = l.splitn(4, SEP);
                Some((parts.next()?.to_string(), (parts.next()?.to_string(), parts.next()?.to_string(), parts.next()?.to_string())))
            })
            .collect()
    };
    let (a, b) = (lines(from), lines(to));
    let both: Vec<(&(String, String, String), &(String, String, String))> = a.iter().filter_map(|(id, x)| b.get(id).filter(|y| y.0 == x.0).map(|y| (x, y))).collect();
    (both.iter().map(|(x, _)| x.1.clone()).collect(), both.iter().map(|(_, y)| y.2.clone()).collect())
}

/// What follows an object's definition to name the functions it calls.
const CALLS: &str = "\n-- calls ";
/// What follows a column's definition, on a line of its own, to name its not null where the schema
/// names it: a change of that name is a change of the column, but no part of what `bare` reads, or
/// of the functions the column calls.
const NOT_NULL_NAMED: &str = "\n-- its not null is named ";

/// A definition without the functions it calls, or the name of its not null.
pub(super) fn bare(def: &str) -> &str {
    let end = [CALLS, NOT_NULL_NAMED].iter().filter_map(|m| def.find(m)).min().unwrap_or(def.len());
    &def[..end]
}

/// The functions a definition says it calls, past `bare`, without the name of its not null.
fn calls_of(def: &str) -> Option<String> {
    let def = match def.split_once(NOT_NULL_NAMED) {
        Some((head, name)) => format!("{head}{}", name.find('\n').map_or("", |k| &name[k..])),
        None => def.to_string(),
    };
    def.split_once(CALLS).map(|(_, calls)| calls.to_string())
}

/// The name a column's definition gives its not null, where the schema names it.
fn not_null_declared(def: &str) -> Option<String> {
    let (_, name) = def.split_once(NOT_NULL_NAMED)?;
    Some(name.split('\n').next().unwrap_or(name).to_string())
}

/// A column's definition as `create table` and `add column` write it.
fn column_def(c: &Row, attribute: bool) -> String {
    let mut parts = vec![c.text("type").to_string()];
    if let Some(collation) = c.get("collation") {
        parts.push(format!("collate {collation}"));
    }
    if attribute {
        return parts.join(" ");
    }
    let options = c.get("identity_options").map(|o| format!(" ({o})")).unwrap_or_default();
    match (c.text("identity"), c.text("generated")) {
        ("a", _) => parts.push(format!("generated always as identity{options}")),
        ("d", _) => parts.push(format!("generated by default as identity{options}")),
        (_, g) if !g.is_empty() => parts.push(format!("generated always as ({}) {}", c.text("def"), if g == "s" { "stored" } else { "virtual" })),
        _ => {
            if let Some(def) = c.get("def") {
                parts.push(format!("default {def}"));
            }
        }
    }
    if c.flag("notnull") {
        parts.push(if c.flag("noinherit") { "not null no inherit" } else { "not null" }.into());
    }
    parts.join(" ")
}

/// A column's definition read back into its parts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Column {
    ty: String,
    collation: Option<String>,
    default: Option<String>,
    identity: Option<String>,
    generated: Option<String>,
    not_null: bool,
    /// Its NOT NULL kept from the table's children.
    no_inherit: bool,
    /// Its NOT NULL not validated against the rows (Postgres 18).
    not_valid: bool,
}

/// Whether changing column `from` to `to` in place sets its default again, from its text: where the
/// default changes, or the column's type or collation does, or the function the default calls. The
/// alterer sets it again on these terms, and a default that can't be read again is refused on them.
fn default_set_again(from: &Object, to: &Object) -> bool {
    let (a, b) = (parse_column(&from.def), parse_column(&to.def));
    b.default.is_some() && (a.default != b.default || a.ty != b.ty || a.collation != b.collation || calls_of(&from.def) != calls_of(&to.def))
}

fn parse_column(def: &str) -> Column {
    let mut c = Column::default();
    let mut rest = bare(def).to_string();
    if let Some(r) = rest.strip_suffix(" not valid") {
        c.not_valid = true;
        rest = r.to_string();
    }
    if let Some(r) = rest.strip_suffix(" no inherit") {
        c.no_inherit = true;
        rest = r.to_string();
    }
    if let Some(r) = rest.strip_suffix(" not null") {
        c.not_null = true;
        rest = r.to_string();
    }
    for marker in [" generated always as identity", " generated by default as identity"] {
        if let Some(at) = rest.find(marker).filter(|at| rest[at + marker.len()..].is_empty() || rest[at + marker.len()..].starts_with(" (")) {
            c.identity = Some(rest[at + 1..].to_string());
            rest = rest[..at].to_string();
        }
    }
    if let Some(at) = rest.find(" generated always as (") {
        c.generated = Some(rest[at + 1..].to_string());
        rest = rest[..at].to_string();
    }
    if let Some(at) = rest.find(" default ") {
        c.default = Some(rest[at + 9..].to_string());
        rest = rest[..at].to_string();
    }
    if let Some(at) = rest.find(" collate ") {
        c.collation = Some(rest[at + 9..].to_string());
        rest = rest[..at].to_string();
    }
    c.ty = rest;
    c
}

/// A column's definition written back from its parts, as `column_def` writes it.
fn render_column(c: &Column) -> String {
    let mut parts = vec![c.ty.clone()];
    if let Some(collation) = &c.collation {
        parts.push(format!("collate {collation}"));
    }
    if let Some(identity) = &c.identity {
        parts.push(identity.clone());
    } else if let Some(generated) = &c.generated {
        parts.push(generated.clone());
    } else if let Some(default) = &c.default {
        parts.push(format!("default {default}"));
    }
    if c.not_null {
        parts.push(if c.no_inherit { "not null no inherit" } else { "not null" }.into());
    }
    parts.join(" ")
}

/// An identity's kind (`always`, `by default`) and its sequence's options as `column_def` writes
/// them: `generated by default as identity (increment by 10 cycle)`.
fn identity_parts(identity: &str) -> (String, BTreeMap<String, String>) {
    let (head, options) = identity.split_once(" (").map(|(h, o)| (h, o.trim_end_matches(')'))).unwrap_or((identity, ""));
    let kind = head.trim_start_matches("generated ").trim_end_matches(" as identity").to_string();
    let words: Vec<&str> = options.split_whitespace().collect();
    let mut out = BTreeMap::new();
    let mut k = 0;
    while k < words.len() {
        match words[k] {
            "start" | "increment" if k + 2 < words.len() => {
                out.insert(format!("{} {}", words[k], words[k + 1]), words[k + 2].to_string());
                k += 3;
            }
            "minvalue" | "maxvalue" | "cache" if k + 1 < words.len() => {
                out.insert(words[k].to_string(), words[k + 1].to_string());
                k += 2;
            }
            word => {
                out.insert(word.to_string(), String::new());
                k += 1;
            }
        }
    }
    (kind, out)
}

/// A create statement of a function or procedure that replaces one of its signature.
fn or_replace(create: &str) -> String {
    let re = regex::Regex::new(r"(?is)^create\s+(function|procedure)\b").expect("a valid pattern");
    if re.is_match(create) {
        format!("{} or replace{}", &create[..6], &create[6..])
    } else {
        create.to_string()
    }
}

/// An enum whose labels are removed or reordered, swapped for a new type: the old one renamed
/// aside, the new one created, each column of it converted through its text (a row holding a
/// removed label fails the conversion, and the file with it), and the old one dropped.
fn swap_enum(name: &str, create: &str, columns: &[String], targets: &[String]) -> Vec<String> {
    let (schema, bare) = split_last(name);
    let aside = if bare.ends_with('"') { format!("{}__old\"", bare.trim_end_matches('"')) } else { format!("{bare}__old") };
    let old = if schema.is_empty() { aside.clone() } else { format!("{schema}.{aside}") };
    let mut out = vec![format!("alter type {name} rename to {aside}"), create.to_string()];
    for c in columns.iter().filter(|c| is_column_line(c)) {
        let parts: Vec<&str> = c.splitn(4, SEP).collect();
        let [table, column, ty, default] = parts[..] else { continue };
        let text = if ty.ends_with("[]") { "text[]" } else { "text" };
        if !default.is_empty() {
            out.push(format!("alter table {table} alter column {column} drop default"));
        }
        out.push(format!("alter table {table} alter column {column} type {ty} using {column}::{text}::{ty}"));
        // A default the target keeps is set back; one it changes is the column's own change to
        // make, after what it calls, and one the old type alone takes can't be set back at all.
        let kept = targets.iter().find(|t| t.splitn(3, SEP).take(2).eq(c.splitn(3, SEP).take(2))).and_then(|t| t.splitn(4, SEP).nth(3)) == Some(default);
        if !default.is_empty() && kept {
            let restored = default.replace(&format!("::{old}"), &format!("::{name}")).replace(&format!("::{aside}"), &format!("::{name}"));
            out.push(format!("alter table {table} alter column {column} set default {restored}"));
        }
    }
    out.push(format!("drop type {old}"));
    out
}

/// What an enum made again (set aside as `<name>__old`) takes to its new type, as the
/// statements after the type is made and those before the old one is dropped: each domain over it
/// both schemas have made again as the target has it (the plan leaves it to this), with its grants
/// and comment, and each composite type's attribute of it both have. One only the target has is
/// made after, and one only the source has dropped before, by the plan.
fn carried_over(from: &Object, to: &Object) -> (Vec<String>, Vec<String>) {
    let (mut before, mut after) = (Vec::new(), Vec::new());
    // A column leaving a domain over the type for the type itself moves to the new domain first,
    // and from there to the type as the plan changes it.
    let of_type: Vec<(String, String)> = to.extra.iter().filter(|l| is_column_line(l)).filter_map(|l| {
        let mut f = l.split(SEP);
        Some((f.next()?.to_string(), f.next()?.to_string()))
    }).collect();
    let both = |a: &[String], b: &[String]| -> Vec<Moved> {
        let mut moved = columns_both(a, b);
        for c in a.chunks(4).filter(|c| c.len() == 4) {
            if of_type.iter().any(|(t, n)| *t == c[0] && *n == c[1]) && !moved.iter().any(|m| m.table == c[0] && m.column == c[1]) {
                moved.push(Moved { table: c[0].clone(), column: c[1].clone(), ty: c[2].clone(), had_default: !c[3].is_empty(), default: String::new() });
            }
        }
        moved
    };
    let (domains_before, domains_after) = domains_moved(from, to, &both, &Moved::through_text);
    before.extend(domains_before);
    after.extend(domains_after);
    before.extend(attributes_moved(from, to));
    (before, after)
}

/// A column moved to another type and back (a type's attribute changing under it): its table,
/// name and type, whether it has a default, which can't be cast with it, and the default the target
/// gives it.
struct Moved {
    table: String,
    column: String,
    ty: String,
    had_default: bool,
    default: String,
}

impl Moved {
    fn defaultless(&self) -> Option<String> {
        self.had_default.then(|| format!("alter table {} alter column {} drop default", self.table, self.column))
    }

    /// The column moved to its type again through its text: an enum's labels, or a type's own text.
    fn through_text(&self) -> String {
        format!("alter table {} alter column {} type {} using {}::text::{}", self.table, self.column, self.ty, self.column, self.ty)
    }

    fn default_back(&self) -> Option<String> {
        (!self.default.is_empty()).then(|| format!("alter table {} alter column {} set default {}", self.table, self.column, self.default))
    }
}

/// The lines an object carries under `what`, each split into its fields.
fn carried(o: &Object, what: &str) -> Vec<Vec<String>> {
    o.extra.iter().filter_map(|l| l.strip_prefix(what)).map(|l| l.split(SEP).map(String::from).collect()).collect()
}

/// The domains over a type made again that `from` and `to` both carry, made again as the target
/// has them (the old set aside and dropped at the end), with their grants and comment, and their
/// columns moved to them: the statements before the old type is dropped, and the drops.
fn domains_moved(from: &Object, to: &Object, both: &dyn Fn(&[String], &[String]) -> Vec<Moved>, moving: &dyn Fn(&Moved) -> String) -> (Vec<String>, Vec<String>) {
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let had = carried(from, DOMAIN);
    for d in carried(to, DOMAIN) {
        let [domain, create, metadata, users @ ..] = &d[..] else { continue };
        let Some([_, _, _, had_users @ ..]) = had.iter().find(|h| h.first() == Some(domain)).map(|h| &h[..]) else { continue };
        let (schema, bare_domain) = split_last(domain);
        let set_aside = if bare_domain.ends_with('"') { format!("{}__old\"", bare_domain.trim_end_matches('"')) } else { format!("{bare_domain}__old") };
        before.push(format!("alter domain {domain} rename to {set_aside}"));
        before.extend(create.split(";\n").map(String::from));
        before.extend(metadata.split(";\n").filter(|m| !m.is_empty()).map(String::from));
        for m in both(had_users, users) {
            before.extend(m.defaultless());
            before.push(moving(&m));
            before.extend(m.default_back());
        }
        after.push(format!("drop domain {}", if schema.is_empty() { set_aside } else { format!("{schema}.{set_aside}") }));
    }
    (before, after)
}

/// The composite types' attributes `from` and `to` both carry made the type the target gives
/// them again (the type made again under its name), each composite type's together, its columns
/// made text once around them.
fn attributes_moved(from: &Object, to: &Object) -> Vec<String> {
    let had = carried(from, ATTRIBUTE);
    let mut composites: BTreeMap<String, (Vec<String>, Vec<Moved>)> = BTreeMap::new();
    for a in carried(to, ATTRIBUTE) {
        let [composite, attribute, ty, users @ ..] = &a[..] else { continue };
        let Some([_, _, _, had_users @ ..]) = had.iter().find(|h| h.first() == Some(composite) && h.get(1) == Some(attribute)).map(|h| &h[..]) else { continue };
        let entry = composites.entry(composite.clone()).or_insert_with(|| (Vec::new(), columns_both(had_users, users)));
        entry.0.push(format!("alter type {composite} alter attribute {attribute} type {ty}"));
    }
    composites.values().flat_map(|(statements, columns)| through_text(columns, statements)).collect()
}

/// The columns of the composite types whose attributes `from` and `to` both carry.
fn attribute_columns(from: &Object, to: &Object) -> Vec<Moved> {
    let had = carried(from, ATTRIBUTE);
    carried(to, ATTRIBUTE).iter().filter_map(|a| had.iter().find(|h| h.get(..2) == a.get(..2)).map(|h| columns_both(h.get(3..).unwrap_or_default(), a.get(3..).unwrap_or_default()))).flatten().collect()
}

/// The columns of its own a domain carries, as fields.
fn columns_of(o: &Object) -> Vec<String> {
    o.extra.iter().find_map(|l| l.strip_prefix(COLUMNS_OF)).map(|l| l.split(SEP).map(String::from).collect()).unwrap_or_default()
}

/// A domain's base type, without its collation.
fn domain_base(o: &Object) -> String {
    o.extra.iter().find_map(|l| l.strip_prefix("base ")).map(|b| b.split(" collate ").next().unwrap_or(b).to_string()).unwrap_or_default()
}

/// Whether a domain's base type changes, which makes it again.
fn domain_rebased(from: &Object, to: &Object) -> bool {
    let base = |o: &Object| o.extra.iter().find_map(|l| l.strip_prefix("base ")).map(String::from);
    from.def.starts_with("domain ") && to.def.starts_with("domain ") && base(from) != base(to)
}

/// The columns a composite type or its attribute carries, as fields.
fn used_by(o: &Object) -> Vec<String> {
    o.extra.iter().find_map(|l| l.strip_prefix(USED_BY)).map(|l| l.split(SEP).map(String::from).collect()).unwrap_or_default()
}

/// The columns (table, name, type and default) that lines of both sides carry, which are there to
/// move, each with the target's default.
fn columns_both(a: &[String], b: &[String]) -> Vec<Moved> {
    let columns = |list: &[String]| -> Vec<Vec<String>> { list.chunks(4).filter(|c| c.len() == 4).map(|c| c.to_vec()).collect() };
    let b = columns(b);
    columns(a)
        .into_iter()
        .filter_map(|c| {
            let target = b.iter().find(|d| d[0] == c[0] && d[1] == c[1])?;
            Some(Moved { table: c[0].clone(), column: c[1].clone(), ty: c[2].clone(), had_default: !c[3].is_empty(), default: target[3].clone() })
        })
        .collect()
}

/// Whether a domain's change checks its values again: a check added or changed, or not null set.
fn domain_validates(from: &Object, to: &Object) -> bool {
    if !from.def.starts_with("domain ") || !to.def.starts_with("domain ") {
        return false;
    }
    let checks = |o: &Object| -> BTreeSet<String> { o.extra.iter().filter(|l| l.starts_with("check ")).cloned().collect() };
    let not_null = |o: &Object| o.extra.iter().any(|l| l == "not null");
    !checks(to).is_subset(&checks(from)) || (not_null(to) && !not_null(from))
}

/// `statements` with each column made text before them and its type again after: the change of a
/// type's attribute, which Postgres refuses while a column has the type.
fn through_text(columns: &[Moved], statements: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in columns {
        out.extend(m.defaultless());
        out.push(format!("alter table {} alter column {} type text using {}::text", m.table, m.column, m.column));
    }
    out.extend(statements.iter().cloned());
    for m in columns {
        out.push(format!("alter table {} alter column {} type {} using {}::text::{}", m.table, m.column, m.ty, m.column, m.ty));
        out.extend(m.default_back());
    }
    out
}

/// The defaults of a type's columns that tables hold from others (a child's, a partition's), which
/// move with those others' columns: each taken off its own table before the move, and set back after
/// where the target keeps it.
fn held_defaults(from: &Object, to: &Object) -> (Vec<String>, Vec<String>) {
    let lines = |o: &Object| -> Vec<Vec<String>> { o.extra.iter().filter_map(|l| l.strip_prefix(HELD_COLUMN)).map(|h| h.split(SEP).map(String::from).collect()).collect() };
    let target = lines(to);
    let (mut off, mut back) = (Vec::new(), Vec::new());
    for h in lines(from) {
        let [table, column, _, default] = &h[..] else { continue };
        if default.is_empty() {
            continue;
        }
        off.push(format!("alter table only {table} alter column {column} drop default"));
        // One the target changes is the column's own change to set, after what it calls.
        if let Some(d) = target.iter().find(|g| g.first() == Some(table) && g.get(1) == Some(column)).and_then(|g| g.get(3)).filter(|d| *d == default) {
            back.push(format!("alter table only {table} alter column {column} set default {d}"));
        }
    }
    (off, back)
}

/// `through_text` around a type's change, with the defaults of the columns tables hold from those
/// it moves taken off before and set back after.
fn through_text_held(from: &Object, to: &Object, statements: &[String]) -> Vec<String> {
    let columns = columns_both(&used_by(from), &used_by(to));
    if columns.is_empty() {
        return through_text(&columns, statements);
    }
    let (off, back) = held_defaults(from, to);
    [off, through_text(&columns, statements), back].concat()
}

/// Where a composite type's attributes would end in another order than the target's (an attribute
/// added before others, which Postgres adds last, or several added, which the plan would add by
/// their names), the attributes from the first out of place on, which are dropped and added again
/// in the target's order, the statements, and the columns they move. Where attributes the type's
/// columns hold are dropped, the columns move to a copy of the type as it is, through their text,
/// and back by each attribute's name, which keeps every value as it was; an array of the type,
/// which no single expression takes back by name, leaves the change refused (None).
fn reorder_attributes(from: &Object, to: &Object) -> Option<(Vec<String>, Vec<String>, Vec<String>)> {
    let members = |o: &Object| -> Vec<(String, String)> { o.extra.iter().filter_map(|l| l.strip_prefix(MEMBER)).filter_map(|l| l.split_once(SEP)).map(|(n, d)| (n.to_string(), d.to_string())).collect() };
    let (a, b) = (members(from), members(to));
    let names = |m: &[(String, String)]| -> Vec<String> { m.iter().map(|(n, _)| n.clone()).collect() };
    let (an, bn) = (names(&a), names(&b));
    let expected: Vec<&String> = an.iter().filter(|n| bn.contains(n)).chain(bn.iter().filter(|n| !an.contains(n))).collect();
    // Several attributes added at the end are added here too, in the target's order, which the
    // plan would otherwise give by their names.
    let added = bn.iter().filter(|n| !an.contains(n)).count();
    let first = expected.iter().zip(&bn).position(|(x, y)| *x != y).or_else(|| (added > 1).then(|| bn.len() - added))?;
    // The type's columns move only where attributes they hold are dropped and added again.
    let dropped = bn[first..].iter().any(|n| an.contains(n));
    // A type tables are made of keeps their columns' order, which no statement changes: attributes
    // are added at its end, with the tables' columns.
    let typed = to.extra.iter().any(|l| l == TYPED_BY);
    if typed && dropped {
        return None;
    }
    let cascade = if typed { " cascade" } else { "" };
    let moved_columns = if dropped { columns_both(&used_by(from), &used_by(to)) } else { Vec::new() };
    if moved_columns.iter().any(|m| m.ty.ends_with("[]")) {
        return None;
    }
    let name = to.id.strip_prefix("type ")?;
    let (schema, bare) = split_last(name);
    let aside = if bare.ends_with('"') { format!("{}__old\"", bare.trim_end_matches('"')) } else { format!("{bare}__old") };
    let aside = if schema.is_empty() { aside } else { format!("{schema}.{aside}") };
    let mut out = Vec::new();
    let (held_off, held_back) = if moved_columns.is_empty() { Default::default() } else { held_defaults(from, to) };
    // The copy is of the type as it is when this runs, after the plan drops what the target lacks.
    if !moved_columns.is_empty() {
        out.push(format!("create type {aside} as ({})", a.iter().filter(|(n, _)| bn.contains(n)).map(|(n, d)| format!("{n} {d}")).collect::<Vec<_>>().join(", ")));
    }
    out.extend(held_off);
    for m in &moved_columns {
        out.extend(m.defaultless());
        out.push(format!("alter table {} alter column {} type {aside} using {}::text::{aside}", m.table, m.column, m.column));
    }
    for n in bn[first..].iter().filter(|n| an.contains(n)) {
        out.push(format!("alter type {name} drop attribute {n}"));
    }
    for (n, d) in &b[first..] {
        out.push(format!("alter type {name} add attribute {n} {d}{cascade}"));
    }
    for m in &moved_columns {
        let fields: Vec<String> = b.iter().map(|(n, d)| if an.contains(n) { format!("({}).{n}::{d}", m.column) } else { format!("null::{d}") }).collect();
        out.push(format!("alter table {} alter column {} type {} using case when {} then null else row({})::{} end", m.table, m.column, m.ty, null_test(&m.column), fields.join(", "), m.ty));
        out.extend(m.default_back());
    }
    out.extend(held_back);
    if !moved_columns.is_empty() {
        out.push(format!("drop type {aside}"));
    }
    let columns = moved_columns.iter().map(|m| format!("column {}.{}", m.table, m.column)).collect();
    Some((bn[first..].to_vec(), out, columns))
}

/// How an enum's labels change, from `from` to `to`.
struct EnumChange {
    /// The labels before and after, each as written.
    before: Vec<String>,
    after: Vec<String>,
    /// Whether the target uses a label it adds (a default, a check), which a label added in a
    /// transaction can't be in it: the labels are added and committed before what uses them, a
    /// migration of its own, rather than the type made again, which copies every table with a
    /// column of it.
    used: bool,
    /// Whether a label goes or moves.
    reorders: bool,
}

impl EnumChange {
    fn of(from: &Object, to: &Object) -> EnumChange {
        let labels = |def: &str| -> Vec<String> { literal_list(def.trim_start_matches("enum (").trim_end_matches(')')) };
        let (a, b) = (labels(&from.def), labels(&to.def));
        let kept: Vec<&String> = b.iter().filter(|l| a.contains(l)).collect();
        let used = b.iter().filter(|l| !a.contains(l)).any(|l| to.extra.iter().filter(|x| !x.starts_with(AGAIN)).any(|x| names_label(x, l)));
        let reorders = kept.len() != a.len() || kept.iter().zip(&a).any(|(x, y)| *x != y);
        EnumChange { before: a, after: b, used, reorders }
    }

    /// Whether the type is made again, rather than given its new labels in place.
    fn remakes(&self) -> bool {
        self.reorders
    }
}

/// Whether a column's value is null, in a conversion. Not `is null`, which Postgres 18 leaves at the
/// column's position in the table altered when it takes the conversion on to a child or partition
/// holding the column at another (failing, or reading another column), and which a composite value
/// of null attributes answers true.
fn null_test(column: &str) -> String {
    format!("num_nulls({column}) = 1")
}

/// The element of an array first in its storage order, whatever its bounds and its dimensions
/// (Postgres keeps at most six): a subscript of 1 is not it where the bounds start elsewhere
/// (`'[0:1]={10,20}'`), and is null for an array of more than one dimension.
fn first_element(name: &str) -> String {
    let arms: Vec<String> = (1..=6).map(|n| format!("when {n} then {name}{}", (1..=n).map(|d| format!("[array_lower({name}, {d})]")).collect::<String>())).collect();
    format!("case array_ndims({name}) {} end", arms.join(" "))
}

pub struct PostgresAlterer {
    /// The server's version (`server_version_num`): Postgres 17 changes a generated column's expression in place.
    pub version: i64,
    /// The casts the server makes in assignment (`pg_cast`'s implicit and assignment ones), each a
    /// source and a target type as `format_type` names them, without a modifier.
    pub assignment: BTreeSet<(String, String)>,
    /// The string types (`typcategory` S): any type converts to one in assignment, through its text
    /// form, with no `pg_cast` row.
    pub strings: BTreeSet<String>,
    /// Every other cast the server has, made only when written (`::`).
    pub explicit: BTreeSet<(String, String)>,
    /// The enums and domains of the schema a plan starts from and of the one it reaches.
    pub types: std::cell::RefCell<[BTreeMap<String, TypeOf>; 2]>,
    /// Names in the target that must be free for a new constraint.
    pub constraints: std::cell::RefCell<BTreeSet<String>>,
    /// Whether the server is Aurora DSQL, which moves a sequence to its start in a form of its own
    /// ([`moved_to_start`]).
    pub dsql: bool,
}

/// What a type a column's values convert by is: an enum, whose values convert to another enum's by
/// their labels, or a domain, whose values are those of its base type.
#[derive(Clone, Debug, PartialEq)]
pub enum TypeOf {
    Enum,
    Domain(String),
}

/// How a column's values of one type become another's.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Conversion {
    /// The server converts them itself, in assignment: no `using`.
    Assigned,
    /// By a cast the server has, written.
    Cast,
    /// Through their text, which the server has no cast for: kept only from one enum to another,
    /// by its labels; any other pair `narrows` refuses, since the text of a value need not mean
    /// the same as the other type (an integer of milliseconds read as seconds of an interval).
    Text,
}

impl PostgresAlterer {
    fn taken_not_null(&self, from: &Object, to: &Object) -> bool {
        let Some(name) = not_null_name(from).filter(|n| made_not_null(n)) else { return false };
        if not_null_name(to).as_ref() == Some(&name) {
            return false;
        }
        let Some(table) = to.owner.as_deref().and_then(|s| s.strip_prefix("table ")) else { return false };
        self.constraints.borrow().contains(&format!("constraint {table}.{name}"))
    }

    /// The casts the server behind `db` makes in assignment, named as the schema's columns name
    /// their types: read under an empty search_path, which qualifies every type outside pg_catalog.
    pub async fn read(db: &mut Db, version: i64) -> Result<PostgresAlterer, Error> {
        db.exec("set search_path = ''").await?;
        let read = async {
            let rows = db.rows("select format_type(castsource, null) as s, format_type(casttarget, null) as t, castcontext as c from pg_cast").await?;
            let strings = db.rows("select format_type(oid, null) as t from pg_type where typcategory = 'S'").await?;
            Ok::<_, Error>((rows, strings))
        }
        .await;
        db.exec("reset search_path").await?;
        let (rows, strings) = read?;
        let assignment = rows.iter().filter(|r| r.text("c") != "e").map(|r| (r.text("s").to_string(), r.text("t").to_string())).collect();
        let explicit = rows.iter().filter(|r| r.text("c") == "e").map(|r| (r.text("s").to_string(), r.text("t").to_string())).collect();
        let strings = strings.iter().map(|r| r.text("t").to_string()).collect();
        Ok(PostgresAlterer { version, assignment, strings, explicit, types: Default::default(), constraints: Default::default(), dsql: db.is_dsql() })
    }

    /// A type as its values are, with whether it is an enum: a domain as the type under it, as far
    /// down as domains go, in the schema the plan starts from or (`target`) the one it reaches.
    fn underlying(&self, ty: &str, target: bool) -> (String, bool) {
        let types = self.types.borrow();
        let known = &types[usize::from(target)];
        let (mut element, mut array) = (ty.to_string(), false);
        let mut is_enum = false;
        for _ in 0..=known.len() {
            // A domain over an array is an array of the array's element.
            if let Some(e) = element.strip_suffix("[]") {
                element = e.to_string();
                array = true;
            }
            match known.get(&element) {
                Some(TypeOf::Domain(base)) => element = base.clone(),
                Some(TypeOf::Enum) => {
                    is_enum = true;
                    break;
                }
                None => break,
            }
        }
        if array {
            element.push_str("[]");
        }
        (element, is_enum)
    }

    /// How a column's values of type `from` become `to`. The same type with another modifier
    /// (`varchar(10)`, PostGIS's `geometry(Point,4326)`, an interval's fields) is assigned, the server
    /// checking each value against it.
    fn conversion(&self, from: &str, to: &str) -> Conversion {
        let ((from, _), (to, _)) = (self.underlying(from, false), self.underlying(to, true));
        let (from, to) = (unmodified(&from), unmodified(&to));
        let (from_elem, to_elem) = (from.trim_end_matches("[]"), to.trim_end_matches("[]"));
        let assigns = from.ends_with("[]") == to.ends_with("[]") && (from_elem == to_elem || self.strings.contains(to_elem) || self.assignment.contains(&(from_elem.to_string(), to_elem.to_string())));
        if assigns {
            Conversion::Assigned
        } else if self.strings.contains(from_elem) || self.explicit.contains(&(from_elem.to_string(), to_elem.to_string())) || self.assignment.contains(&(from_elem.to_string(), to_elem.to_string())) {
            Conversion::Cast
        } else {
            Conversion::Text
        }
    }

    /// Whether a column of type `from` becomes `to` without an explicit cast: the same type with
    /// another modifier, or a cast the server makes in assignment, element by element for arrays.
    /// That conversion refuses a value the new type cannot hold (a string too long for its
    /// `varchar(n)`, an integer out of range), where an explicit cast would cut it to fit.
    fn assigns(&self, from: &str, to: &str) -> bool {
        self.conversion(from, to) == Conversion::Assigned
    }

    /// Where the server has no cast from `from` to `to`, and the values would go through their text
    /// with no meaning to keep, what that loses, as `narrows` says it. One enum's labels go to
    /// another's: a value with no label there fails the change.
    fn no_cast(&self, from: &str, to: &str) -> Option<String> {
        let ((x, x_enum), (y, y_enum)) = (self.underlying(from, false), self.underlying(to, true));
        let enums = x_enum && y_enum && x.ends_with("[]") == y.ends_with("[]");
        (self.conversion(from, to) == Conversion::Text && !enums).then(|| super::NO_CAST.to_string())
    }

    /// What a change of a column's values from `from` to `to` loses without failing, written after
    /// the types: a narrower type (a domain's base type's), or their text with no cast.
    fn loss(&self, from: &str, to: &str) -> Option<String> {
        let (x, y) = (self.underlying(from, false).0, self.underlying(to, true).0);
        super::narrowing(&type_class(&x), &type_class(&y)).map(|why| format!("which {why}")).or_else(|| self.no_cast(from, to))
    }
}

/// A type without its modifier, as `pg_cast` names it: `numeric(10,2)` as `numeric`, PostGIS's
/// `geometry(Point,4326)` as `geometry`, `timestamp(3) with time zone` as `timestamp with time zone`,
/// and an interval of some fields (`interval day`, `interval second(3)`) as `interval`.
fn unmodified(ty: &str) -> String {
    static MODIFIER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\([^()]*\)").expect("a valid pattern"));
    static INTERVAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^interval [a-z ]+").expect("a valid pattern"));
    let ty = MODIFIER.replace_all(ty, "").into_owned();
    let array = if ty.ends_with("[]") { "[]" } else { "" };
    let element = ty.trim_end_matches("[]");
    if INTERVAL.is_match(element) {
        return format!("interval{array}");
    }
    ty
}

/// Whether every value of the Postgres type `from` is one of `to` as it is, as format_type writes
/// them, so that converting a column refuses none: a string or bit string no longer than its new
/// length, a numeric with as many digits each side of the point, a time or interval of any
/// precision, a wider integer or float, an integer in a float or a numeric of its digits, and any
/// value as a string type with no length (`strings`), which takes its text.
fn holds_every(from: &str, to: &str, strings: &BTreeSet<String>) -> bool {
    if from == to {
        return true;
    }
    match (from.strip_suffix("[]"), to.strip_suffix("[]")) {
        (Some(f), Some(t)) => return holds_every(f, t, strings),
        (None, None) => {}
        _ => return false,
    }
    let (f, t) = (unmodified(from), unmodified(to));
    if t == to && strings.contains(&t) {
        return true;
    }
    let (Some(m), Some(n)) = (modifiers(from), modifiers(to)) else { return false };
    // Whether a numeric of `whole` digits before the point and `scale` after fits the new numeric.
    let numeric_fits = |whole: i64, scale: i64| match n.as_slice() {
        [] => true,
        [p] => scale == 0 && *p >= whole,
        [p, s] => *s >= scale && p - s >= whole,
        _ => false,
    };
    if f == t {
        return match t.as_str() {
            "character varying" | "character" | "bit varying" => match (m.as_slice(), n.as_slice()) {
                ([a], [b]) => b >= a,
                (_, []) => t != "character",
                _ => false,
            },
            "numeric" => match m.as_slice() {
                [p] => numeric_fits(*p, 0),
                [p, s] => numeric_fits(p - s, *s),
                _ => n.is_empty(),
            },
            "timestamp with time zone" | "timestamp without time zone" | "time with time zone" | "time without time zone" | "interval" => true,
            _ => false,
        };
    }
    match (type_class(from), type_class(to)) {
        (TypeClass::Int(p), TypeClass::Int(q)) | (TypeClass::Float(p), TypeClass::Float(q)) => p <= q,
        (TypeClass::Int(_), TypeClass::Float(_)) => true,
        (TypeClass::Int(bits), TypeClass::Numeric(_)) => numeric_fits(if bits <= 16 { 5 } else if bits <= 32 { 10 } else { 19 }, 0),
        _ => false,
    }
}

/// The numbers in a type's modifier, `[10, 2]` of `numeric(10,2)`, none for a type without one; None
/// where it holds anything but numbers (PostGIS's `geometry(Point,4326)`).
fn modifiers(ty: &str) -> Option<Vec<i64>> {
    let Some((_, rest)) = ty.split_once('(') else { return Some(Vec::new()) };
    let inside = rest.split(')').next()?;
    inside.split(',').map(|n| n.trim().parse::<i64>().ok()).collect()
}

/// A Postgres column type, as format_type writes it, for a change that may lose values.
fn type_class(ty: &str) -> TypeClass {
    static PARAMS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\(([0-9]+)(?:,\s*([0-9]+))?\)").expect("a valid pattern"));
    let ty = ty.trim().to_lowercase();
    if ty.ends_with("[]") {
        return TypeClass::Other;
    }
    let params = PARAMS.captures(&ty).map(|c| (c[1].parse::<u32>().unwrap_or(0), c.get(2).and_then(|s| s.as_str().parse::<u32>().ok())));
    let base = PARAMS.replace(&ty, "").to_string();
    match base.as_str() {
        "smallint" => TypeClass::Int(16),
        "integer" => TypeClass::Int(32),
        "bigint" => TypeClass::Int(64),
        "real" => TypeClass::Float(6),
        "double precision" => TypeClass::Float(15),
        "numeric" => TypeClass::Numeric(params.map(|(_, s)| s.unwrap_or(0))),
        "date" => TypeClass::Date,
        "timestamp with time zone" | "timestamp without time zone" => TypeClass::Timestamp { zone: base.ends_with("with time zone"), precision: params.map_or(6, |(p, _)| p) },
        "time with time zone" | "time without time zone" => TypeClass::Time { zone: base.ends_with("with time zone"), precision: params.map_or(6, |(p, _)| p) },
        "text" | "character varying" | "character" | "name" | "citext" | "\"char\"" => TypeClass::Text,
        "json" => TypeClass::Json,
        "jsonb" => TypeClass::Jsonb,
        "interval" => TypeClass::Interval(None),
        b if b.starts_with("interval ") => TypeClass::Interval(Some(b["interval ".len()..].trim().to_string())),
        _ => TypeClass::Other,
    }
}

impl Alterer for PostgresAlterer {
    fn reads_again(&self, from: &Object, to: &Object) -> bool {
        match to.kind {
            // A NOT NULL added leaves a column's expressions as the server stored them.
            Some(Kind::Column) => default_set_again(from, to) || parse_column(&from.def).generated != parse_column(&to.def).generated,
            _ => true,
        }
    }

    /// A SQL function's body is checked as it's made, against the functions, procedures and
    /// operators it calls, but the server records none of what it calls (a `begin atomic` body
    /// aside), so where the plan makes those too it can't put them first. Its bodies are checked when
    /// they run instead, as pg_dump makes them; the replay of schema.sql has already run each one.
    fn finish(&self, statements: &mut Vec<String>) {
        static ROUTINE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"(?is)^create\s+(or\s+replace\s+)?(function|procedure|operator)\b").expect("a valid pattern"));
        static SQL_BODY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?is)\blanguage\s+sql\b").expect("a valid pattern"));
        // A transaction of nothing but new enum labels joins the one before it, which they need not
        // wait for: the labels of two enums the plan uses commit together, one migration before
        // what uses them.
        let mut k = 0;
        while let Some(at) = statements[k..].iter().position(|s| s == super::COMMIT).map(|p| p + k) {
            let end = statements[at + 1..].iter().position(|s| s == super::COMMIT).map(|p| p + at + 1);
            let labels_only = end.is_some_and(|end| end > at + 1 && statements[at + 1..end].iter().all(|s| s.starts_with("--") || (s.starts_with("alter type ") && s.contains(" add value "))));
            if labels_only {
                statements.remove(at);
                k = at;
            } else {
                k = at + 1;
            }
        }
        let checked = |s: &String| ROUTINE.is_match(s) && SQL_BODY.is_match(s) && !s.to_ascii_lowercase().contains("begin atomic");
        // One alone may read what the plan drops later or never makes (a table `schema.sql` dropped
        // after it), which the server checked as `schema.sql` ran.
        if !statements.iter().any(checked) {
            return;
        }
        statements.insert(0, "set check_function_bodies = off".into());
        statements.push("reset check_function_bodies".into());
    }

    fn narrows(&self, from: &Object, to: &Object) -> Option<String> {
        let (a, b) = (parse_column(&from.def).ty, parse_column(&to.def).ty);
        // A domain's values are its base type's, an array's or not.
        let (ua, ub) = (self.underlying(&a, false).0, self.underlying(&b, true).0);
        // An array's elements change as values of their type do, a value made an array of one
        // among them.
        if ua.ends_with("[]") && !ub.ends_with("[]") {
            return Some(format!("changes from {a} to {b}, which keeps only each array's first element"));
        }
        let element = |t: &str| t.strip_suffix("[]").unwrap_or(t).to_string();
        let (x, y) = if ub.ends_with("[]") { (element(&ua), element(&ub)) } else { (ua, ub) };
        let why = self.loss(&x, &y)?;
        Some(format!("changes from {a} to {b}, {why}"))
    }

    fn refuses(&self, from: &Object, to: &Object) -> Option<String> {
        if from.kind != Some(Kind::Column) {
            return None;
        }
        let (a, b) = (parse_column(&from.def).ty, parse_column(&to.def).ty);
        if a == b {
            return None;
        }
        // A domain's values are its base type's, and a domain's checks may refuse one its base takes.
        let (x, y) = (self.underlying(&a, false).0, self.underlying(&b, true).0);
        (y != b || !holds_every(&x, &y, &self.strings)).then(|| format!("from {a} to {b}"))
    }

    fn refuses_columns(&self, from: &Object, to: &Object) -> Vec<String> {
        let named = |moved: Vec<Moved>| moved.into_iter().map(|m| format!("column {}.{}", m.table, m.column)).collect::<Vec<_>>();
        if from.kind == Some(Kind::Type) && from.def.starts_with("enum (") && to.def.starts_with("enum (") {
            // An enum made again moves its columns to it by their labels, which one it drops fails;
            // one that only adds or moves labels holds every value.
            let change = EnumChange::of(from, to);
            if !change.before.iter().any(|l| !change.after.contains(l)) {
                return Vec::new();
            }
            let own = |o: &Object| -> Vec<String> { o.extra.iter().filter(|l| is_column_line(l)).flat_map(|l| l.split(SEP).map(String::from)).collect() };
            let mut columns = self.converts(from, to);
            columns.extend(named(columns_both(&own(from), &own(to))));
            return columns;
        }
        let mut columns = self.converts(from, to);
        // A domain's new check or not null is checked on the columns of its own too.
        if from.kind == Some(Kind::Type) && domain_validates(from, to) {
            columns.extend(named(columns_both(&columns_of(from), &columns_of(to))));
        }
        columns
    }

    fn narrows_columns(&self, from: &Object, to: &Object) -> Vec<(String, String)> {
        // A domain's base type changing converts its columns' values as theirs would.
        if !domain_rebased(from, to) {
            return Vec::new();
        }
        let (a, b) = (domain_base(from), domain_base(to));
        let name = to.id.strip_prefix("type ").unwrap_or(&to.id);
        // The columns that held its values, by their names before the change (one the change also
        // renames is the planner's to follow): its own and those of the domains over it, which move
        // as its values convert, and those of the composite types with an attribute of it, which
        // move through their text, so that even a cast the server has isn't what converts them.
        let names = |l: &[String]| -> Vec<String> { l.chunks(4).filter(|c| c.len() == 4).map(|c| format!("column {}.{}", c[0], c[1])).collect() };
        let mut converted = names(&columns_of(from));
        let remade = carried(to, DOMAIN);
        for h in carried(from, DOMAIN) {
            if let [domain, _, _, users @ ..] = &h[..] {
                if remade.iter().any(|d| d.first() == Some(domain)) {
                    converted.extend(names(users));
                }
            }
        }
        let attributes = carried(to, ATTRIBUTE);
        let in_text: Vec<String> = carried(from, ATTRIBUTE).iter().filter(|h| attributes.iter().any(|a| a.get(..2) == h.get(..2))).flat_map(|h| names(h.get(3..).unwrap_or_default())).collect();
        let why = self.loss(&a, &b);
        // Through text, a new base type reads the old one's text with its own input, which needn't
        // take it (money's `$12.34` as numeric) or mean the same (a real's shortest decimal read as
        // a double, a time's offset dropped): it does from one enum's labels to another's, and for
        // the widenings whose text the wider type reads exactly, which are the ones taken.
        let ((x, x_enum), (y, y_enum)) = (self.underlying(&a, false), self.underlying(&b, true));
        let strings = ["text", "character varying"];
        // A length or a scale on the new type cuts what its input reads (`'abc '` as `varchar(3)`).
        let widens = unmodified(&y) == y && match (type_class(&x), type_class(&y)) {
            (TypeClass::Int(p), TypeClass::Int(q)) => p <= q,
            (TypeClass::Int(_) | TypeClass::Numeric(_), TypeClass::Numeric(_)) => true,
            (TypeClass::Text, TypeClass::Text) => strings.contains(&unmodified(&x).as_str()) && strings.contains(&unmodified(&y).as_str()),
            _ => false,
        };
        let keeps = x == y || (x_enum && y_enum && x.ends_with("[]") == y.ends_with("[]")) || widens;
        let why_in_text = why.clone().or_else(|| (!keeps).then(|| super::THROUGH_TEXT.to_string()));
        let mut out: Vec<(String, String)> = Vec::new();
        for (columns, why) in [(converted, why), (in_text, why_in_text)] {
            let Some(why) = why else { continue };
            for id in columns {
                if !out.iter().any(|(c, _)| *c == id) {
                    out.push((id, format!("changes from {a} to {b} with its domain {name}, {why}")));
                }
            }
        }
        out
    }

    fn know(&self, from: &Schema, to: &Schema) {
        let types = |s: &Schema| -> BTreeMap<String, TypeOf> {
            s.objects
                .values()
                .filter(|o| o.kind == Some(Kind::Type))
                .filter_map(|o| {
                    let name = o.id.strip_prefix("type ")?.to_string();
                    if o.def.starts_with("enum (") {
                        return Some((name, TypeOf::Enum));
                    }
                    let base = o.def.starts_with("domain ").then(|| o.extra.iter().find_map(|l| l.strip_prefix("base ")))??;
                    Some((name, TypeOf::Domain(base.split(" collate ").next().unwrap_or(base).to_string())))
                })
                .collect()
        };
        *self.types.borrow_mut() = [types(from), types(to)];
        *self.constraints.borrow_mut() = to.objects.values().filter(|o| o.kind == Some(Kind::Constraint)).map(|o| o.id.clone()).collect();
        self.constraints.borrow_mut().extend(to.objects.values().filter_map(|o| {
            let name = not_null_name(o).filter(|n| made_not_null(n))?;
            Some(format!("constraint {}.{name}", o.owner.as_deref()?.strip_prefix("table ")?))
        }));
    }

    fn remakes(&self, from: &Object, to: &Object) -> bool {
        match from.kind {
            Some(Kind::Type) => (from.def.starts_with("enum (") && to.def.starts_with("enum (") && EnumChange::of(from, to).remakes()) || domain_rebased(from, to),
            // A column's type (or collation) changes only with no function body reading it.
            Some(Kind::Column) => {
                let (a, b) = (parse_column(&from.def), parse_column(&to.def));
                a.ty != b.ty || a.collation != b.collation
            }
            _ => false,
        }
    }

    fn around(&self, from: &Object, to: &Object, under: &Object) -> Option<(Vec<String>, Vec<String>)> {
        if from.kind == Some(Kind::ColumnSetting) && from.id.starts_with("statistics index ") && from.def == to.def {
            return Some((vec![], to.create.clone()));
        }
        // An index made on a partitioned table alone, not yet valid, which the server would make
        // again on every partition around a change of its column, making it valid: dropped before,
        // and made again after as the target has it.
        if from.kind == Some(Kind::Index) && from.def.contains(PARTITIONED_INVALID) && to.def.contains(PARTITIONED_INVALID) {
            return Some((from.drop.clone(), to.create.clone()));
        }
        // A child's column whose type changes with its parent's has its own default taken off
        // first, which may not cast: its own change sets the target's after.
        if from.kind == Some(Kind::Column) && from.extra.iter().any(|l| l == "inherited") && under.kind == Some(Kind::Column) {
            let (a, b) = (parse_column(&from.def), parse_column(&to.def));
            let table = from.owner.as_deref()?.strip_prefix("table ")?;
            let name = super::last_written(from.id.strip_prefix("column ")?);
            return (a.default.is_some() && a.ty != b.ty).then(|| (vec![format!("alter table only {table} alter column {name} drop default")], vec![]));
        }
        // A publication naming a column (in a column list or a row filter) refuses the column's
        // change: its table leaves the publication around it, and comes back as the target lists it.
        let name = from.id.strip_prefix("publication ")?;
        let table = under.owner.as_deref()?.strip_prefix("table ")?;
        let item = |o: &Object| -> Option<String> {
            let objects = o.extra.iter().find_map(|l| l.strip_prefix("objects "))?;
            publication_items(objects).into_iter().find(|i| i.strip_prefix(&format!("table only {table}")).is_some_and(|rest| rest.is_empty() || rest.starts_with(" (") || rest.starts_with(" where ")))
        };
        let had = item(from)?;
        if !had.contains(" (") && !had.contains(" where ") {
            return None;
        }
        // What it publishes set back whole, as its own change would set it.
        let back = to.extra.iter().find_map(|l| l.strip_prefix("objects ")).filter(|o| !o.is_empty()).map(|o| format!("alter publication {name} set {o}"));
        Some((vec![format!("alter publication {name} drop table only {table}")], back.into_iter().collect()))
    }

    fn kept_from(&self, from: &Object, to: &Object, gone: &Object) -> Option<(Vec<String>, Vec<String>)> {
        // A column a table only inherits from this parent alone, which it keeps where the parent's
        // goes: the table leaves the parent before and takes it again after, which leaves the column
        // its own. A column it declares too stays, but for its not null, which Postgres 18 keeps
        // inherited from a parent's column that is gone, past dropping: it leaves the parent too.
        // Where a parent that keeps its column holds it still, it stays.
        if from.kind != Some(Kind::Column) || !from.extra.iter().any(|l| l == "inherited") || to.deps.iter().any(|d| *d != gone.id && d.starts_with("column ") && from.deps.contains(d)) {
            return None;
        }
        // A column it declares keeps itself, and keeps a not null of its own too: only one a parent's
        // not null gave it needs the parent left.
        let declared = !from.create.is_empty();
        if declared && !(parse_column(&from.def).not_null && parse_column(&gone.def).not_null) {
            return None;
        }
        let table = from.owner.as_deref()?.strip_prefix("table ")?;
        // It leaves every parent it keeps and takes each again in its order, which keeps the order
        // of its parents and leaves the column its own whichever of them held it. A parent it is
        // not to keep its own change leaves.
        let parents = |o: &Object| o.extra.iter().find_map(|l| l.strip_prefix(TABLE_PARENTS)).map(names_in).unwrap_or_default();
        // Those the table's own change leaves and takes again, to put its parents in order, it
        // leaves first itself.
        let again = parents_again(&parents(from), &parents(to));
        let kept: Vec<String> = parents(from).into_iter().filter(|p| parents(to).contains(p) && !again.contains(p)).collect();
        if kept.is_empty() {
            return None;
        }
        // Taken again after the table's own change, which took the rest: each parent the target
        // lists after one of these is left and taken again too, to keep the target's order.
        let has = parents(to);
        let first = has.iter().position(|p| kept.contains(p)).unwrap_or(0);
        let mut back = Vec::new();
        for p in &has[first..] {
            if !kept.contains(p) {
                back.push(format!("alter table {table} no inherit {p}"));
            }
            back.push(format!("alter table {table} inherit {p}"));
        }
        Some((kept.iter().map(|p| format!("alter table {table} no inherit {p}")).collect(), back))
    }

    fn waits_for(&self, from: &Object, to: &Object) -> Vec<String> {
        // A table that joins a parent adds copies of the parent's checks first: after the parent's
        // own, which wait for what they call.
        // And after the parents' columns it is to hold, which it must have alike as it joins.
        if to.kind != Some(Kind::Table) || !joins_or_leaves(from, to).0 {
            return Vec::new();
        }
        let part = |what: &str| to.extra.iter().find_map(|l| l.strip_prefix(what)).map(String::from);
        let mut parents = part("inherits ").map(|p| names_in(&p)).unwrap_or_default();
        parents.extend(part("partition of ").as_deref().and_then(split_qualified).map(|(p, _)| p.to_string()));
        let copies: Vec<String> = to.extra.iter().filter_map(|l| l.strip_prefix(COPIED_CONSTRAINT)?.split(SEP).next()).map(String::from).collect();
        let columns: Vec<String> = to.extra.iter().filter_map(|l| l.strip_prefix(TABLE_COLUMN)?.split(SEP).nth(2)).map(String::from).collect();
        let mut out: Vec<String> = parents.iter().flat_map(|p| copies.iter().map(move |c| format!("constraint {p}.{c}"))).collect();
        out.extend(parents.iter().flat_map(|p| columns.iter().map(move |c| format!("column {p}.{c}"))));
        // A parent's check may be a copy itself, of an ancestor's: what the copies call, as the
        // target records them, is made first too.
        out.extend(to.extra.iter().filter_map(|l| l.strip_prefix(COPY_READS)).map(String::from));
        out
    }

    fn copies_read(&self, from: &Object, to: &Object) -> Vec<String> {
        // A table that leaves a parent drops its copies of the parent's checks after it leaves. One
        // it added itself before it joined is its own as well, which the parent's drop leaves: what
        // the check calls, as the copy's own records say, goes after the table's change.
        if from.kind != Some(Kind::Table) || !joins_or_leaves(from, to).1 {
            return Vec::new();
        }
        from.extra.iter().filter_map(|l| l.strip_prefix(COPY_READS)).map(String::from).collect()
    }

    fn binds(&self, from: &Object, to: &Object) -> bool {
        // A table made a table of a type, whose columns then change only with the type's attributes.
        let of = |o: &Object| o.extra.iter().find_map(|l| l.strip_prefix("of ")).map(String::from);
        to.kind == Some(Kind::Table) && of(to).is_some() && of(from) != of(to)
    }

    fn loses(&self, from: &Object, to: &Object) -> Vec<String> {
        // A table that leaves another drops itself the columns it had from it that the target
        // lacks, with their values; a generated column's are its expression's, which go with none.
        if from.kind != Some(Kind::Table) {
            return Vec::new();
        }
        let generated = generated_columns(from);
        columns_left(from, to).into_iter().map(|(id, _)| id).filter(|id| !generated.contains(id)).collect()
    }

    fn releases(&self, from: &Object, to: &Object) -> bool {
        // A partition detached, whose indexes stop being its table's, or a table that stops
        // inheriting from a parent, whose columns of that parent's become its own.
        let part = |o: &Object, what: &str| o.extra.iter().find_map(|l| l.strip_prefix(what)).map(String::from);
        let parents = |o: &Object| part(o, "inherits ").map(|p| names_in(&p)).unwrap_or_default();
        // Or one it leaves and takes again, to put its parents in order.
        to.kind == Some(Kind::Table) && ((part(from, "partition of ").is_some() && part(from, "partition of ") != part(to, "partition of ")) || parents(from).iter().any(|p| !parents(to).contains(p)) || !parents_again(&parents(from), &parents(to)).is_empty() || (part(from, "of ").is_some() && part(from, "of ") != part(to, "of ")))
    }

    fn takes_along(&self, from: &Object, to: &Object) -> Vec<String> {
        if to.kind == Some(Kind::Table) {
            // Those attached as the attach makes them; one attached by a statement of its own runs
            // that statement after, its index there already. And the columns it adds or drops as it
            // joins or leaves another table or a type.
            let mut along: Vec<String> = made_before_attach(from, to).into_iter().filter(|(_, _, by_statement)| !by_statement).map(|(id, _, _)| id).collect();
            along.extend(columns_joined(from, to).into_iter().map(|(id, _)| id));
            along.extend(columns_left(from, to).into_iter().map(|(id, _)| id));
            along.extend(constraints_carried(from, to).0);
            return along;
        }
        if let Some((moved, _, _)) = reorder_attributes(from, to) {
            let name = from.id.strip_prefix("type ").unwrap_or_default();
            return moved.iter().map(|m| format!("column {name}.{m}")).collect();
        }
        if !self.remakes(from, to) {
            return Vec::new();
        }
        // The domains over an enum both have, which its change makes again from the target's.
        let domains = |o: &Object| -> BTreeSet<String> { o.extra.iter().filter_map(|l| l.strip_prefix(DOMAIN)).filter_map(|l| l.split(SEP).next()).map(|d| format!("type {d}")).collect() };
        domains(from).intersection(&domains(to)).cloned().collect()
    }

    fn converts(&self, from: &Object, to: &Object) -> Vec<String> {
        let mut moved: Vec<Moved> = Vec::new();
        match from.kind {
            Some(Kind::Type) if domain_rebased(from, to) => {
                moved = columns_both(&columns_of(from), &columns_of(to));
                moved.extend(attribute_columns(from, to));
                let had = carried(from, DOMAIN);
                for d in carried(to, DOMAIN) {
                    if let Some(h) = had.iter().find(|h| h.first() == d.first()) {
                        moved.extend(columns_both(h.get(3..).unwrap_or_default(), d.get(3..).unwrap_or_default()));
                    }
                }
            }
            Some(Kind::Type) if self.remakes(from, to) => {
                let had = carried(from, DOMAIN);
                for d in carried(to, DOMAIN) {
                    if let Some(h) = had.iter().find(|h| h.first() == d.first()) {
                        moved.extend(columns_both(h.get(3..).unwrap_or_default(), d.get(3..).unwrap_or_default()));
                    }
                }
                moved.extend(attribute_columns(from, to));
            }
            Some(Kind::Type) if reorder_attributes(from, to).is_some() => return reorder_attributes(from, to).map(|(_, _, columns)| columns).unwrap_or_default(),
            Some(Kind::Column) if from.owner.as_deref().is_some_and(|o| o.starts_with("type ")) => moved = columns_both(&used_by(from), &used_by(to)),
            Some(Kind::Type) if domain_validates(from, to) => moved = columns_both(&used_by(from), &used_by(to)),
            _ => {}
        }
        moved.into_iter().map(|m| format!("column {}.{}", m.table, m.column)).collect()
    }

    fn unhook(&self, from: &Object, to: &Object) -> Option<(Vec<String>, Vec<String>)> {
        let table = from.owner.as_deref()?.strip_prefix("table ")?;
        let name = super::last_written(from.id.strip_prefix("column ")?);
        // A partitioned table's default is its own, as its alterer sets it: each partition's is set
        // apart.
        let only = if (to.extra.iter().any(|l| l == "partitioned") && parse_column(&from.def).ty == parse_column(&to.def).ty) || to.extra.iter().any(|l| l == INHERITED_FROM) { "only " } else { "" };
        let at = format!("alter table {only}{table} alter column {name}");
        let drop = parse_column(&from.def).default.map(|_| format!("{at} drop default"));
        // Set under the name the column has then, where the plan renames it.
        let now = format!("alter table {only}{} alter column {}", to.owner.as_deref()?.strip_prefix("table ")?, super::last_written(to.id.strip_prefix("column ")?));
        let set = parse_column(&to.def).default.map(|d| format!("{now} set default {d}"));
        Some((drop.into_iter().collect(), set.into_iter().collect()))
    }

    fn renames_as(&self, from: &Object, to: &Object) -> bool {
        // Two indexes of one table alike but for their names.
        let unnamed = |o: &Object| -> Option<String> {
            let name = super::last_written(o.id.strip_prefix("index ")?);
            Some(o.def.replacen(&format!(" INDEX {name} ON "), " INDEX ON ", 1))
        };
        from.kind == Some(Kind::Index) && to.kind == Some(Kind::Index) && unnamed(from).is_some() && unnamed(from) == unnamed(to)
    }

    fn rename(&self, from: &Object, to: &Object) -> Option<Vec<String>> {
        if from.kind == Some(Kind::Index) {
            return Some(vec![format!("alter index {} rename to {}", from.id.strip_prefix("index ")?, super::last_written(to.id.strip_prefix("index ")?))]);
        }
        let table = to.owner.as_deref()?.strip_prefix("table ")?;
        let (old, new) = (super::last_written(&from.id), super::last_written(&to.id));
        // Its not null keeps its name, which is no part of the column unless the schema names it:
        // one named otherwise on either side is a change of the column, which renames it.
        Some(vec![format!("alter table {table} rename column {old} to {new}")])
    }

    fn renamed_under(&self, from: &Object, renamed: &BTreeMap<String, String>) -> Option<String> {
        if !matches!(from.kind, Some(Kind::Constraint | Kind::Index)) {
            return None;
        }
        let own = from.owner.as_deref()?.strip_prefix("table ")?;
        // A foreign key's referenced columns are another table's, which it depends on, or its own
        // table's where it names that; else a table the plan doesn't read, whose names it can't tell.
        let referenced = from.deps.iter().filter_map(|d| column_of(d)).map(|(t, _)| t).find(|t| t != own).or_else(|| references(&from.def).is_none_or(|r| r == own || own.ends_with(&format!(".{r}"))).then(|| own.to_string()));
        let names = |table: &str| -> BTreeMap<String, String> { renamed.iter().filter_map(|(old, new)| Some((column_of(old)?, column_of(new)?))).filter(|((t, _), _)| t == table).map(|((_, old), (_, new))| (catalog_name(&old), new)).collect() };
        renamed_key(&from.def, &names(own), referenced.map(|r| names(&r)).as_ref())
    }

    fn fills(&self, column: &Object, schema: &Schema) -> bool {
        // The server fills each row with the column's value as it adds one with a default, an
        // identity or a generated expression, a constant default included, or of a domain with a
        // default or a constraint, its base domains' included.
        fn constrained(schema: &Schema, id: &str) -> bool {
            schema.objects.get(id).filter(|t| t.def.starts_with("domain ")).is_some_and(|t| t.extra.iter().any(|l| l.starts_with("default ") || l.starts_with("check ") || l == "not null") || t.deps.iter().any(|d| constrained(schema, d)))
        }
        let c = parse_column(&column.def);
        column.kind == Some(Kind::Column) && (c.default.is_some() || c.identity.is_some() || c.generated.is_some() || column.deps.iter().any(|d| constrained(schema, d)))
    }

    fn validates(&self, from: &Object, to: &Object) -> bool {
        domain_validates(from, to)
    }

    fn keeps_values(&self, from: &Object, to: &Object) -> bool {
        // A default, a not null and an identity change no value the column holds.
        let values = |def: &str| {
            let c = parse_column(def);
            (c.ty, c.collation, c.generated)
        };
        from.kind == Some(Kind::Column) && values(&from.def) == values(&to.def)
    }

    fn changes(&self, from: &Object, to: &Object) -> bool {
        from.def != to.def || (to.kind == Some(Kind::Column) && not_null_name(from) != not_null_name(to)
            && (to.extra.iter().any(|s| s == REQUESTED_NOT_NULL) || self.taken_not_null(from, to)))
    }

    fn same_column(&self, from: &Object, to: &Object) -> bool {
        // A retained prefix and its continuation are replays of the same history. The attribute
        // number survives even if the table, both columns and their constraints were all renamed.
        if to.extra.iter().any(|s| s == "rewind") {
            if let Some(num) = to.extra.iter().find(|s| s.starts_with("attribute ")) {
                return from.extra.contains(num);
            }
        }
        // Constraint names are unique within a table and survive a column rename. On a rewind
        // they can be all that distinguishes two columns with the same type and default.
        not_null_name(from).is_some_and(|name| not_null_name(to).as_ref() == Some(&name))
    }

    fn keeps(&self, from: &Object, to: &Object) -> bool {
        // A foreign key, alike but for stored expressions its columns lose, which keep their values.
        let parts = |def: &str| -> (String, Vec<String>) {
            let mut parts = def.split("\n-- computes ").map(String::from);
            (parts.next().unwrap_or_default(), parts.collect())
        };
        let ((a, was), (b, is)) = (parts(&from.def), parts(&to.def));
        from.kind == Some(Kind::Constraint) && a.starts_with("FOREIGN KEY") && a == b && is.len() < was.len() && is.iter().all(|e| was.contains(e))
    }

    fn alter(&self, from: &Object, to: &Object) -> Option<Vec<String>> {
        let (table, name) = match to.kind? {
            Kind::Column => {
                let rest = to.id.strip_prefix("column ")?;
                let name = super::last_written(rest);
                (rest.strip_suffix(name.as_str())?.strip_suffix('.')?.to_string(), name)
            }
            _ => (String::new(), String::new()),
        };
        match to.kind? {
            // A composite type's attribute takes another type in place.
            Kind::Column if to.owner.as_deref().is_some_and(|o| o.starts_with("type ")) => {
                let b = parse_column(&to.def);
                let ty = to.owner.as_deref()?.strip_prefix("type ")?;
                let collate = b.collation.as_deref().map(|c| format!(" collate {c}")).unwrap_or_default();
                let cascade = if to.extra.iter().any(|l| l == CASCADE) { " cascade" } else { "" };
                // A type tables are made of changes their columns with it, but with no conversion of
                // their values: where the server assigns no value of the old type to the new, each
                // leaves its type around the change, its column converted as any column's.
                let a = parse_column(&from.def);
                let tables: Vec<&str> = to.extra.iter().filter_map(|l| l.strip_prefix(TYPED_TABLE)?.split_once(SEP)).map(|(t, _)| t).filter(|t| from.extra.iter().any(|l| l.strip_prefix(TYPED_TABLE).is_some_and(|f| f.split(SEP).next() == Some(*t)))).collect();
                if !cascade.is_empty() && !tables.is_empty() && a.ty != b.ty && !self.assigns(&a.ty, &b.ty) {
                    let value = if self.conversion(&a.ty, &b.ty) == Conversion::Cast { format!("{name}::{}", b.ty) } else { format!("{name}::text::{}", b.ty) };
                    let mut out: Vec<String> = tables.iter().map(|t| format!("alter table {t} not of")).collect();
                    // Its default, which the conversion takes no `using` to, goes first: the column's
                    // own change sets the target's after.
                    let defaulted = |t: &str| to.extra.iter().chain(&from.extra).filter_map(|l| l.strip_prefix(TYPED_TABLE)).any(|l| l.split(SEP).next() == Some(t) && l.ends_with(&format!("{SEP}true")));
                    out.extend(tables.iter().filter(|t| defaulted(t)).map(|t| format!("alter table {t} alter column {name} drop default")));
                    out.extend(tables.iter().map(|t| format!("alter table {t} alter column {name} type {}{collate} using {value}", b.ty)));
                    out.push(format!("alter type {ty} alter attribute {name} type {}{collate}", b.ty));
                    out.extend(tables.iter().map(|t| format!("alter table {t} of {ty}")));
                    return Some(through_text_held(from, to, &out));
                }
                Some(through_text_held(from, to, &[format!("alter type {ty} alter attribute {name} type {}{collate}{cascade}", b.ty)]))
            }
            // A partition's column changes with its parent's, but for a default or a not null of
            // its own, set after the parent's.
            // A column a parent has too changes type with the parent's: what is its own changes after.
            Kind::Column if to.extra.iter().any(|l| l == "inherited" || l == TYPED) => {
                let (a, b) = (parse_column(&from.def), parse_column(&to.def));
                // A column the table had of its own, which it is to take from a parent too, changes
                // as any column's, before the table takes the parent.
                let own = |o: &Object| Object { extra: o.extra.iter().filter(|l| *l != "inherited" && *l != TYPED).cloned().collect(), ..o.clone() };
                if !from.extra.iter().any(|l| l == "inherited" || l == TYPED) {
                    return self.alter(&own(from), &own(to));
                }
                // What the column declares of its own beside (a generated expression, an identity)
                // changes as any column's, from the column as the parent's change leaves it: of the
                // new type already, with nothing of a type change to do again here.
                if a.generated != b.generated || a.identity != b.identity {
                    let own = |o: &Object, def: String| Object { def, extra: o.extra.iter().filter(|l| *l != "inherited" && *l != TYPED).cloned().collect(), ..o.clone() };
                    let after_parent = Column { ty: b.ty.clone(), collation: b.collation.clone(), ..a.clone() };
                    // Its not null still to validate stays so, which the rendering leaves out.
                    let def = format!("{}{}", render_column(&after_parent), if a.not_valid { " not valid" } else { "" });
                    return self.alter(&own(from, def), &own(to, to.def.clone()));
                }
                let at = format!("alter table {table} alter column {name}");
                let mut out = Vec::new();
                match (&a.default, &b.default) {
                    (Some(_), None) => out.push(format!("{at} drop default")),
                    (x, Some(y)) if x.as_ref() != Some(y) || a.ty != b.ty => out.push(format!("{at} set default {y}")),
                    _ => {}
                }
                // A not null a parent gave, on a table that leaves its parents, goes with the table's
                // change, once it leaves.
                let left = from.extra.iter().any(|l| l == "inherited") && !to.extra.iter().any(|l| l.starts_with(TABLE_PARENTS));
                if let Some(sql) = local_not_null(from, to, &table, &name) {
                    out.push(sql);
                } else if a.not_null != b.not_null && !(left && !b.not_null) {
                    out.push(format!("{at} {} not null", if b.not_null { "set" } else { "drop" }));
                }
                Some(out)
            }
            // A table's own column that is to be a partition's changes as any column's, before the
            // table is attached: its type, its identity, as its partitioned table's has them.
            Kind::Column if to.extra.iter().any(|l| l == "partition") && !from.extra.iter().any(|l| l == "partition") => {
                let plain = |o: &Object| Object { extra: o.extra.iter().filter(|l| *l != "partition" && *l != "partitioned").cloned().collect(), ..o.clone() };
                self.alter(&plain(from), &plain(to))
            }
            Kind::Column if to.extra.iter().any(|l| l == "partition") => {
                let (a, b) = (parse_column(&from.def), parse_column(&to.def));
                // A default set on a partitioned table alone, which its partitions say for themselves.
                let only = if to.extra.iter().any(|l| l == "partitioned") { "only " } else { "" };
                let (at, at_default) = (format!("alter table {table} alter column {name}"), format!("alter table {only}{table} alter column {name}"));
                let mut out = Vec::new();
                if a.ty == b.ty && a.generated.is_none() && b.generated.is_none() && a.identity.is_none() && b.identity.is_none() {
                    match (&a.default, &b.default) {
                        (Some(_), None) => out.push(format!("{at_default} drop default")),
                        (x, Some(y)) if x.as_ref() != Some(y) => out.push(format!("{at_default} set default {y}")),
                        _ => {}
                    }
                    // A not null left unvalidated is added as a constraint of its own, which no
                    // column statement writes; setting not null validates one.
                    if b.not_null && b.not_valid && (!a.not_null || !a.not_valid) {
                        if a.not_null {
                            out.push(format!("{at} drop not null"));
                        }
                        let named = to.extra.iter().find_map(|l| l.strip_prefix("not null name ")).map(|n| format!("constraint {n} ")).unwrap_or_default();
                        out.push(format!("alter table {table} add {named}not null {name} not valid"));
                    } else if let Some(sql) = local_not_null(from, to, &table, &name) {
                        out.push(sql);
                    } else if a.not_null != b.not_null || (a.not_valid && !b.not_valid) {
                        out.push(format!("{at} {} not null", if b.not_null { "set" } else { "drop" }));
                    }
                }
                Some(out)
            }
            // A foreign table's column changes as a table's does, but for the rows it holds none of:
            // a new type takes no `using`, which Postgres refuses there.
            Kind::Column if to.extra.iter().any(|l| l == "foreign") => {
                let plain = Object { extra: to.extra.iter().filter(|l| *l != "foreign").cloned().collect(), ..to.clone() };
                let statements = self.alter(from, &plain)?;
                Some(statements.into_iter().map(|s| if s.contains(" type ") { s.split(" using ").next().unwrap_or(&s).to_string() } else { s }).collect())
            }
            Kind::Column => {
                let (mut a, mut b) = (parse_column(&from.def), parse_column(&to.def));
                // The text `schema.sql` declared its default and generation with, where it is known.
                let declared = |what: &str| to.extra.iter().find_map(|l| l.strip_prefix(what)).map(String::from);
                let declared_default = declared("default ");
                let declared_generated = declared("generated ");
                let at = format!("alter table {table} alter column {name}");
                let mut out = Vec::new();
                // Which no `drop default` reaches while the identity stands: the identity goes, the
                // default after, and the identity comes back past the rows (below).
                if from.def.contains("(a default beside its identity)") && !to.def.contains("(a default beside its identity)") {
                    if a.identity.take().is_some() {
                        out.push(format!("{at} drop identity"));
                    }
                    out.push(format!("{at} drop default"));
                }
                if a.generated != b.generated {
                    // An expression changes in place from Postgres 17; anything else about generation is a new column.
                    match (&a.generated, &b.generated) {
                        (Some(x), Some(y)) if self.version >= 170000 && x.ends_with(" stored") && y.ends_with(" stored") => {
                            let expr = declared_generated.map(|g| format!("({g})")).unwrap_or_else(|| y.trim_start_matches("generated always as ").trim_end_matches(" stored").to_string());
                            out.push(format!("{at} set expression as {expr}"));
                        }
                        // A stored column stops being generated in place, keeping its values.
                        (Some(x), None) if self.version >= 130000 && x.ends_with(" stored") => out.push(format!("{at} drop expression")),
                        _ => return None,
                    }
                }
                let type_changes = a.ty != b.ty || a.collation != b.collation;
                // The same default calling another function is set again.
                let recalls = calls_of(&from.def) != calls_of(&to.def);
                if recalls && a.generated.is_some() && a.generated == b.generated {
                    return None;
                }
                if a.identity.is_some() && b.identity.is_none() {
                    out.push(format!("{at} drop identity"));
                }
                // Set default replaces one; one is dropped only to go, or around a type change,
                // which would cast it.
                // A partitioned table's default changes on it alone, where its type stays: each
                // partition sets its own, which may differ.
                // A table others inherit from changes its own default alone too, whatever its type:
                // each child's is the child's own change.
                let alone = (!type_changes && to.extra.iter().any(|l| l == "partitioned")) || to.extra.iter().any(|l| l == INHERITED_FROM);
                let at_default = if alone { format!("alter table only {table} alter column {name}") } else { at.clone() };
                if a.default.is_some() && (b.default.is_none() || type_changes) {
                    out.push(format!("{at_default} drop default"));
                }
                let (unmake, remake) = if type_changes { around(from, to) } else { (vec![], vec![]) };
                if type_changes {
                    out.extend(unmake);
                    let collate = b.collation.as_deref().map(|c| format!(" collate {c}")).unwrap_or_default();
                    // A domain's values are its base type's, an array's or not.
                    let (ua, ub) = (self.underlying(&a.ty, false).0, self.underlying(&b.ty, true).0);
                    let element = ub.strip_suffix("[]").filter(|_| !ua.ends_with("[]"));
                    let first = ua.strip_suffix("[]").filter(|_| !ub.ends_with("[]"));
                    if let Some(from_element) = first {
                        // An array becomes its first element, which `narrows` says loses the rest.
                        let first = first_element(&name);
                        let value = match self.conversion(from_element, &b.ty) {
                            Conversion::Assigned => first,
                            Conversion::Cast => format!("({first})::{}", b.ty),
                            Conversion::Text => format!("({first})::text::{}", b.ty),
                        };
                        out.push(format!("{at} type {}{collate} using {value}", b.ty));
                    } else if let Some(element) = element {
                        // A value becomes an array of one element, and a null stays null. Where the
                        // server converts the value in assignment, it does here too, refusing one
                        // the element's type can't hold rather than cutting it to fit.
                        let value = match self.conversion(&a.ty, element) {
                            Conversion::Assigned => name.clone(),
                            Conversion::Cast => format!("{name}::{element}"),
                            Conversion::Text => format!("{name}::text::{element}"),
                        };
                        out.push(format!("{at} type {}{collate} using case when {} then null else array[{value}] end", b.ty, null_test(&name)));
                    } else {
                        match self.conversion(&a.ty, &b.ty) {
                            Conversion::Assigned => out.push(format!("{at} type {}{collate}", b.ty)),
                            Conversion::Cast => out.push(format!("{at} type {}{collate} using {name}::{}", b.ty, b.ty)),
                            // No cast between them: through their text, by an enum's labels (any
                            // other pair `narrows` refuses until accepted).
                            Conversion::Text => {
                                let text = if b.ty.ends_with("[]") { "text[]" } else { "text" };
                                out.push(format!("{at} type {}{collate} using {name}::{text}::{}", b.ty, b.ty));
                            }
                        }
                    }
                    out.extend(remake);
                }
                if default_set_again(from, to) {
                    if let Some(d) = declared_default {
                        b.default = Some(d);
                    }
                    out.push(format!("{at_default} set default {}", b.default.as_deref().unwrap_or_default()));
                }
                // An identity needs its column not null first.
                let mut not_null_done = false;
                // A not null the target names itself, made under that name.
                let declared = |o: &Object| if o.extra.iter().any(|s| s == REQUESTED_NOT_NULL) { not_null_name(o) } else { not_null_declared(&o.def) };
                if a.identity.is_none() && b.identity.is_some() && b.not_null && !a.not_null && !b.no_inherit {
                    out.push(match declared(to) {
                        Some(n) => format!("alter table {table} add constraint {n} not null {name}"),
                        None => format!("{at} set not null"),
                    });
                    not_null_done = true;
                }
                match (&a.identity, &b.identity) {
                    (None, Some(kind)) => {
                        let named = identity_sequence(to).map(|n| named_identity(kind, &n)).unwrap_or_else(|| kind.clone());
                        out.push(format!("{at} add {named}"));
                        // A new identity starts past the rows the table holds, or its first insert
                        // collides: moved as a sequence's new start is, so that a file that reads
                        // every row to do it is named. Its start and step are the identity's own,
                        // Postgres's where it names none. It passes every row, none of which it
                        // gave: one past its bounds fails the file rather than being passed over.
                        let (_, options) = identity_parts(kind);
                        let increment = options.get("increment by").map_or("1", |v| v.as_str());
                        let (first, edge) = if increment.starts_with('-') { ("-1", "maxvalue") } else { ("1", "minvalue") };
                        let start = options.get("start with").or(options.get(edge)).map_or(first, |v| v.as_str());
                        let sequence = format!("pg_get_serial_sequence({}, {})", literal(&table), literal(&unquoted(&name)));
                        let (read, moved) = moved_to_start(&sequence, start, increment, "'-infinity'::numeric", "'infinity'::numeric", self.dsql);
                        out.extend(read);
                        out.push(moved);
                    }
                    (Some(x), Some(y)) if x != y => {
                        let ((kx, ox), (ky, oy)) = (identity_parts(x), identity_parts(y));
                        let mut set = Vec::new();
                        if kx != ky {
                            set.push(format!("set generated {ky}"));
                        }
                        // Each option as it takes effect, its default where none is written: the
                        // bounds follow the direction and the column's type, and the start the bounds.
                        let effective = |o: &BTreeMap<String, String>, ty: &str| -> BTreeMap<String, String> {
                            let (low, high) = match ty {
                                "smallint" => ("-32768", "32767"),
                                "integer" => ("-2147483648", "2147483647"),
                                _ => ("-9223372036854775808", "9223372036854775807"),
                            };
                            let descending = o.get("increment by").is_some_and(|i| i.starts_with('-'));
                            let mut out = BTreeMap::new();
                            out.insert("increment by".to_string(), o.get("increment by").cloned().unwrap_or_else(|| "1".into()));
                            out.insert("minvalue".to_string(), o.get("minvalue").cloned().unwrap_or_else(|| if descending { low.into() } else { "1".into() }));
                            out.insert("maxvalue".to_string(), o.get("maxvalue").cloned().unwrap_or_else(|| if descending { "-1".into() } else { high.into() }));
                            let start = o.get("start with").cloned().unwrap_or_else(|| out[if descending { "maxvalue" } else { "minvalue" }].clone());
                            out.insert("start with".to_string(), start);
                            out.insert("cache".to_string(), o.get("cache").cloned().unwrap_or_else(|| "1".into()));
                            out
                        };
                        let (ex, ey) = (effective(&ox, &a.ty), effective(&oy, &b.ty));
                        for key in ["increment by", "minvalue", "maxvalue", "start with", "cache"] {
                            if ex[key] != ey[key] {
                                set.push(format!("set {key} {}", ey[key]));
                            }
                        }
                        // One whose new bounds share no value with its old ones starts again: every
                        // value it gave lies outside them. Otherwise it keeps its place.
                        let bound = |e: &BTreeMap<String, String>, key: &str| e[key].parse::<i128>().unwrap_or_default();
                        let disjoint = bound(&ey, "maxvalue") < bound(&ex, "minvalue") || bound(&ey, "minvalue") > bound(&ex, "maxvalue");
                        if disjoint {
                            set.push("restart".into());
                        }
                        // Bounds that close in past where the sequence stands move it to the new
                        // bound first, which the change otherwise refuses: every value it gave lies
                        // beyond that bound, so none is given again.
                        let descending = ey["increment by"].starts_with('-');
                        let (edge, beyond) = if descending { ("maxvalue", ">") } else { ("minvalue", "<") };
                        let closes = if descending { bound(&ey, edge) < bound(&ex, edge) } else { bound(&ey, edge) > bound(&ex, edge) };
                        if closes && !disjoint {
                            let sequence = format!("pg_get_serial_sequence({}, {})", literal(&table), literal(&unquoted(&name)));
                            out.push(format!(
                                "select setval(q.seq, {0}, false) from (select {sequence} as seq) q join pg_sequences s on format('%I.%I', s.schemaname, s.sequencename) = q.seq where coalesce(s.last_value, s.start_value) {beyond} {0}",
                                ey[edge]
                            ));
                        }
                        if ox.contains_key("cycle") != oy.contains_key("cycle") {
                            set.push(if oy.contains_key("cycle") { "set cycle".into() } else { "set no cycle".into() });
                        }
                        // A start moved ahead moves the sequence where it hasn't got that far, as a
                        // table made from the schema starts there: the table read before the alter,
                        // the sequence moved after it, under its lock.
                        let moved = (ahead(&ex["start with"], &ey["start with"], descending) && !disjoint).then(|| {
                            let sequence = format!("pg_get_serial_sequence({}, {})", literal(&table), literal(&unquoted(&name)));
                            moved_to_start(&sequence, &ey["start with"], &ey["increment by"], &ey["minvalue"], &ey["maxvalue"], self.dsql)
                        });
                        if let Some((Some(read), _)) = &moved {
                            out.push(read.clone());
                        }
                        if !set.is_empty() {
                            out.push(format!("{at} {}", set.join(" ")));
                        }
                        if let Some((_, restart)) = moved {
                            out.push(restart);
                        }
                    }
                    _ => {}
                }
                // A NOT NULL kept from the table's children is added as a constraint of its own, and
                // so is one left unvalidated, by its name; setting not null validates one. One a
                // parent gives, on a table that leaves its parents, goes with the table's change,
                // once it leaves: the server drops none a parent gives.
                let left = from.extra.iter().any(|l| l == "inherited") && !to.extra.iter().any(|l| l.starts_with(TABLE_PARENTS));
                if a.not_null && (!b.not_null || a.no_inherit != b.no_inherit || (b.not_valid && !a.not_valid)) && !(left && !b.not_null) {
                    out.push(format!("{at} drop not null"));
                }
                // Inherited columns need not have a name in their definition, even where the
                // child adds a locally named not null of its own.
                let added_name = || declared(to).or_else(|| not_null_name(to).filter(|n| !made_not_null(n)));
                if b.not_null && b.not_valid && (!a.not_null || !a.not_valid) {
                    out.push(match added_name() {
                        Some(nn) => format!("alter table {table} add constraint {nn} not null {name} not valid"),
                        None => format!("alter table {table} add not null {name} not valid"),
                    });
                } else if b.not_null && (!a.not_null || a.no_inherit != b.no_inherit || (a.not_valid && !b.not_valid)) && !not_null_done {
                    // A not null the target names otherwise than Postgres would is added under its name.
                    let named = added_name().filter(|_| !a.not_null || a.no_inherit != b.no_inherit);
                    out.push(match named {
                        Some(n) if b.no_inherit => format!("alter table {table} add constraint {n} not null {name} no inherit"),
                        _ if b.no_inherit => format!("alter table {table} add not null {name} no inherit"),
                        Some(n) => format!("alter table {table} add constraint {n} not null {name}"),
                        None => format!("{at} set not null"),
                    });
                }
                // A not null kept, under the name the target gives it where either names it itself
                // (`constraint a_required not null`); one made above is made under that name. A
                // column's rename and a table's joining rename theirs.
                let dropped = out.iter().any(|s| s.ends_with(" drop not null"));
                if a.not_null && b.not_null && !dropped && self.taken_not_null(from, to) {
                    // A new constraint needs the old name. Only a server that has the conflicting
                    // not null needs this rename; Postgres 17 has no such constraint.
                    let (now, want) = (not_null_name(from)?, not_null_name(to)?);
                    let guard = format!("select from pg_constraint where conrelid = {}::regclass and contype = 'n' and conname = {}", literal(&table), literal(&unquoted(&now)));
                    let body = format!("begin if exists ({guard}) then alter table {table} rename constraint {now} to {want}; end if; end");
                    out.push(format!("do {}", literal(&body)));
                } else if a.not_null && b.not_null && !dropped && (declared(from).is_some() || declared(to).is_some()) {
                    let made = default_not_null(&table, &unquoted(&name));
                    let made = if made.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') { made } else { crate::db::ident(&made) };
                    let want = declared(to).unwrap_or(made);
                    if let Some(now) = not_null_name(from).filter(|now| unquoted(now) != unquoted(&want)) {
                        out.push(format!("alter table {table} rename constraint {now} to {want}"));
                    }
                }
                Some(out)
            }
            Kind::Type if to.def.starts_with("enum (") && from.def.starts_with("enum (") => {
                // New labels only, the old ones kept in their order: each added beside its neighbour.
                let change = EnumChange::of(from, to);
                let (a, b) = (&change.before, &change.after);
                let name = to.id.strip_prefix("type ")?;
                if change.remakes() {
                    let (unmake, remake) = around(from, to);
                    let mut out = unmake;
                    // The columns both have: one the plan drops is gone before, one it adds comes after.
                    let plain = |l: &&String| is_column_line(l);
                    // A column entering a domain over the type converts with them, and enters the
                    // new domain after, as the plan changes it.
                    let entering = |c: &str| -> bool {
                        let mut f = c.split(SEP);
                        let (Some(t), Some(n)) = (f.next(), f.next()) else { return false };
                        carried(to, DOMAIN).iter().any(|d| d.get(3..).unwrap_or_default().chunks(4).any(|u| u.len() == 4 && u[0] == t && u[1] == n))
                    };
                    // A column the target holds from another table (one that is to be a partition)
                    // is one both have.
                    let held = |c: &str| to.extra.iter().filter_map(|l| l.strip_prefix(HELD_COLUMN)).any(|h| h.splitn(3, SEP).take(2).eq(c.splitn(3, SEP).take(2)));
                    let mut kept: Vec<String> = from.extra.iter().filter(plain).filter(|c| to.extra.iter().filter(plain).any(|t| t.splitn(3, SEP).take(2).eq(c.splitn(3, SEP).take(2))) || entering(c) || held(c)).cloned().collect();
                    // A column a table holds from another and has as its own in the target (its
                    // table leaves the other first) converts as its own; one it holds in both keeps
                    // its own default off while the other's conversion reaches it, and back after.
                    let held_lines = |o: &Object| -> Vec<Vec<String>> { o.extra.iter().filter_map(|l| l.strip_prefix(HELD_COLUMN)).map(|h| h.split(SEP).map(String::from).collect()).collect() };
                    let mut held_off = Vec::new();
                    let mut held_back = Vec::new();
                    for h in held_lines(from) {
                        let (Some(t), Some(c)) = (h.first(), h.get(1)) else { continue };
                        let own_after = to.extra.iter().filter(plain).find(|l| l.splitn(3, SEP).take(2).eq([t.as_str(), c.as_str()]));
                        // One the target no longer has goes with its table or column.
                        let held_after = held_lines(to).into_iter().any(|g| g.first() == Some(t) && g.get(1) == Some(c));
                        if own_after.is_none() && !held_after {
                            continue;
                        }
                        if own_after.is_some() {
                            kept.push([t.clone(), c.clone(), h.get(2).cloned().unwrap_or_default(), h.get(3).cloned().unwrap_or_default()].join(SEP));
                        } else if let Some(default) = h.get(3).filter(|d| !d.is_empty()) {
                            held_off.push(format!("alter table only {t} alter column {c} drop default"));
                            let kept_default = held_lines(to).into_iter().any(|g| g.first() == Some(t) && g.get(1) == Some(c) && g.get(3) == Some(default));
                            if kept_default {
                                held_back.push(format!("alter table only {t} alter column {c} set default {}", default.replace(&format!("::{}__old", name), &format!("::{name}"))));
                            }
                        }
                    }
                    // Each with the default the target gives it, which is set back where unchanged.
                    // A column the target holds from another (one that is to be a partition) has its
                    // default there.
                    let targets: Vec<String> = kept
                        .iter()
                        .filter_map(|c| {
                            to.extra.iter().filter(plain).find(|t| t.splitn(3, SEP).take(2).eq(c.splitn(3, SEP).take(2))).cloned().or_else(|| {
                                to.extra.iter().filter_map(|l| l.strip_prefix(HELD_COLUMN)).find(|h| h.splitn(3, SEP).take(2).eq(c.splitn(3, SEP).take(2))).map(String::from)
                            })
                        })
                        .collect();
                    let mut swap = swap_enum(name, &to.create[0], &kept, &targets);
                    let last = swap.pop();
                    let (before, after) = carried_over(from, to);
                    let made = swap.drain(..2.min(swap.len())).collect::<Vec<_>>();
                    // The tables made of a type with an attribute of it, in both, leave their type
                    // around the change.
                    let typed = |o: &Object| -> BTreeSet<(String, String)> { o.extra.iter().filter_map(|l| l.strip_prefix(TYPED_TABLE)?.split_once(SEP)).map(|(t, c)| (t.to_string(), c.to_string())).collect() };
                    let typed: Vec<(String, String)> = typed(from).intersection(&typed(to)).cloned().collect();
                    out.extend(made);
                    out.extend(held_off);
                    out.extend(typed.iter().map(|(t, _)| format!("alter table {t} not of")));
                    out.extend(before);
                    out.extend(swap);
                    out.extend(remake);
                    out.extend(to.extra.iter().filter_map(|l| l.strip_prefix(AGAIN)).map(String::from));
                    out.extend(after);
                    out.extend(typed.iter().map(|(t, c)| format!("alter table {t} of {c}")));
                    out.extend(held_back);
                    out.extend(last);
                    return Some(out);
                }
                let mut out = Vec::new();
                for (k, label) in b.iter().enumerate() {
                    if a.contains(label) {
                        continue;
                    }
                    // Beside a label there already: the one before it, else the next the type had.
                    match b[..k].iter().rev().find(|l| a.contains(l) || out.iter().any(|s: &String| s.contains(l.as_str()))) {
                        Some(before) => out.push(format!("alter type {name} add value {label} after {before}")),
                        None => match b[k + 1..].iter().find(|l| a.contains(l)) {
                            Some(next) => out.push(format!("alter type {name} add value {label} before {next}")),
                            None => out.push(format!("alter type {name} add value {label}")),
                        },
                    }
                }
                if change.used {
                    out.push(super::COMMIT.to_string());
                }
                Some(out)
            }
            Kind::Type if to.def.starts_with("composite (") && from.def.starts_with("composite (") => Some(reorder_attributes(from, to).map(|(_, statements, _)| statements).unwrap_or_default()),
            Kind::Type if to.def.starts_with("domain ") && from.def.starts_with("domain ") => {
                // A domain's default, NOT NULL and checks change in place; its base type does not.
                let part = |o: &Object, what: &str| o.extra.iter().find_map(|l| l.strip_prefix(what)).map(String::from);
                let name = to.id.strip_prefix("type ")?;
                // Its base type changes by making it again under its name, its columns (and those of
                // the domains over it) moved to the new one as the old base type's values become the
                // new one's, and its grants and comment set again.
                if part(from, "base ") != part(to, "base ") {
                    let (old_base, new_base) = (domain_base(from), domain_base(to));
                    let conversion = self.conversion(&old_base, &new_base);
                    let moving = |m: &Moved| match conversion {
                        Conversion::Assigned => format!("alter table {} alter column {} type {}", m.table, m.column, m.ty),
                        // The server casts the old domain's values to the new one through their base
                        // types, whatever arrays and domains over it the column's type wraps them in.
                        Conversion::Cast => format!("alter table {} alter column {} type {} using {}::{}", m.table, m.column, m.ty, m.column, m.ty),
                        Conversion::Text => m.through_text(),
                    };
                    let (schema, bare) = split_last(name);
                    let aside = if bare.ends_with('"') { format!("{}__old\"", bare.trim_end_matches('"')) } else { format!("{bare}__old") };
                    let mut out = vec![format!("alter domain {name} rename to {aside}")];
                    out.extend(to.create.iter().cloned());
                    out.extend(to.extra.iter().filter_map(|l| l.strip_prefix(AGAIN)).map(String::from));
                    let (domains_before, domains_after) = domains_moved(from, to, &columns_both, &moving);
                    out.extend(domains_before);
                    out.extend(attributes_moved(from, to));
                    for m in columns_both(&columns_of(from), &columns_of(to)) {
                        out.extend(m.defaultless());
                        out.push(moving(&m));
                        out.extend(m.default_back());
                    }
                    out.extend(domains_after);
                    out.push(format!("drop domain {}", if schema.is_empty() { aside } else { format!("{schema}.{aside}") }));
                    return Some(out);
                }
                let at = format!("alter domain {name}");
                let mut out = Vec::new();
                match (part(from, "default "), part(to, "default ")) {
                    (Some(_), None) => out.push(format!("{at} drop default")),
                    (a, Some(b)) if a.as_ref() != Some(&b) => out.push(format!("{at} set default {}", part(to, "declared default ").unwrap_or(b))),
                    _ => {}
                }
                let not_null = |o: &Object| o.extra.iter().any(|l| l == "not null");
                match (not_null(from), not_null(to)) {
                    (true, false) => out.push(format!("{at} drop not null")),
                    (false, true) => out.push(format!("{at} set not null")),
                    _ => {}
                }
                let checks = |o: &Object| -> BTreeMap<String, String> { o.extra.iter().filter_map(|l| l.strip_prefix("check ")).filter_map(name_first).map(|(n, d)| (n.to_string(), d.to_string())).collect() };
                let (a, b) = (checks(from), checks(to));
                for (check, def) in &a {
                    if b.get(check) != Some(def) {
                        out.push(format!("{at} drop constraint {check}"));
                    }
                }
                for (check, def) in &b {
                    if a.get(check) != Some(def) {
                        let declared = to.extra.iter().find_map(|l| l.strip_prefix(&format!("declared check {check} "))).and_then(|text| {
                            let close = declared::closing(def, 6)?;
                            Some(format!("CHECK ({text}){}", &def[close + 1..]))
                        });
                        out.push(format!("{at} add constraint {check} {}", declared.unwrap_or_else(|| def.clone())));
                    }
                }
                // Postgres checks no value inside a composite column against a domain: it refuses
                // the change while such a column has the domain, so the column is text meanwhile,
                // and its values are checked as they come back.
                if domain_validates(from, to) {
                    return Some(through_text(&columns_both(&used_by(from), &used_by(to)), &out));
                }
                Some(out)
            }
            Kind::Sequence => {
                let name = to.id.strip_prefix("sequence ")?;
                // Bounds that close in past where it stands move it to the new bound first, which
                // the change otherwise refuses; bounds that share no value with the old ones start
                // it again, every value it gave lying outside them.
                let ((_, ex), (_, ey)) = (identity_parts(&format!("sequence ({})", from.def)), identity_parts(&format!("sequence ({})", to.def)));
                let bound = |e: &BTreeMap<String, String>, key: &str| e.get(key).and_then(|v| v.parse::<i128>().ok()).unwrap_or_default();
                let disjoint = bound(&ey, "maxvalue") < bound(&ex, "minvalue") || bound(&ey, "minvalue") > bound(&ex, "maxvalue");
                let descending = ey.get("increment by").is_some_and(|i| i.starts_with('-'));
                let (edge, beyond) = if descending { ("maxvalue", ">") } else { ("minvalue", "<") };
                let closes = if descending { bound(&ey, edge) < bound(&ex, edge) } else { bound(&ey, edge) > bound(&ex, edge) };
                let mut out = Vec::new();
                if closes && !disjoint {
                    let at = ey.get(edge).cloned().unwrap_or_default();
                    out.push(format!(
                        "select setval({0}, {at}, false) from pg_sequences s where format('%I.%I', s.schemaname, s.sequencename)::regclass = {0}::regclass and coalesce(s.last_value, s.start_value) {beyond} {at}",
                        literal(name)
                    ));
                }
                // A start moved ahead moves it where it hasn't got that far: the columns it gives
                // values to read before the alter, it moved after, under the alter's lock.
                let start = ey.get("start with").cloned().unwrap_or_default();
                let moved = (ahead(ex.get("start with").map_or("", |s| s.as_str()), &start, descending) && !disjoint).then(|| {
                    let bound = |key: &str| ey.get(key).cloned().unwrap_or_default();
                    moved_to_start(&literal(name), &start, ey.get("increment by").map_or("1", |i| i.as_str()), &bound("minvalue"), &bound("maxvalue"), self.dsql)
                });
                if let Some((Some(read), _)) = &moved {
                    out.push(read.clone());
                }
                out.push(format!("alter sequence {name} {}{}", to.def, if disjoint { " restart" } else { "" }));
                if let Some((_, restart)) = moved {
                    out.push(restart);
                }
                Some(out)
            }
            Kind::Extension => {
                let name = to.id.strip_prefix("extension ")?;
                Some(vec![format!("alter extension {name} set schema {}", to.def)])
            }
            Kind::Table => {
                // A table's logging, options, partition bound and parent change in place; what it
                // is (partitioned, foreign) does not.
                let name = to.id.strip_prefix("table ")?;
                let part = |o: &Object, what: &str| o.extra.iter().find_map(|l| l.strip_prefix(what)).map(String::from);
                if part(from, "shape ") != part(to, "shape ") {
                    return None;
                }
                let mut out = Vec::new();
                // What it leaves first (a parent, a table it is a partition of, a type it is made of),
                // with the columns it no longer has; then what it joins, with the columns it is to
                // have from it before, and a partition's indexes under its table's.
                let (was, is) = (part(from, "partition of "), part(to, "partition of "));
                let (had, has) = (part(from, "inherits ").map(|p| names_in(&p)).unwrap_or_default(), part(to, "inherits ").map(|p| names_in(&p)).unwrap_or_default());
                let (was_of, is_of) = (part(from, "of "), part(to, "of "));
                if was != is {
                    if let Some((parent, _)) = was.as_deref().and_then(split_qualified) {
                        out.push(format!("alter table {parent} detach partition {name}"));
                    }
                }
                // A parent taken is appended to those it has: those the target lists after one it
                // takes leave first, and come back in the target's order.
                let again = parents_again(&had, &has);
                let again: Vec<&String> = again.iter().collect();
                for parent in had.iter().filter(|p| !has.contains(p)).chain(again.iter().copied()) {
                    out.push(format!("alter table {name} no inherit {parent}"));
                }
                if was_of.is_some() && was_of != is_of {
                    out.push(format!("alter table {name} not of"));
                }
                out.extend(columns_left(from, to).into_iter().map(|(_, drop)| drop));
                out.extend(constraints_carried(from, to).1);
                // A not null a column had from the parents it leaves, all of them, which the target
                // lacks, is the table's own once it leaves, and goes then.
                if !had.is_empty() && has.is_empty() {
                    let lines = |o: &Object| -> Vec<Vec<String>> { o.extra.iter().filter_map(|l| l.strip_prefix(TABLE_COLUMN)).map(|l| l.split(SEP).map(String::from).collect()).collect() };
                    let not_null = |f: &Vec<String>| f.get(6).is_some_and(|n| n == "not null");
                    let target = lines(to);
                    for f in lines(from).iter().filter(|f| f.get(5).map(String::as_str) == Some("inherited") && f.get(1).map(String::as_str) != Some("partition") && not_null(f)) {
                        if target.iter().any(|t| t.first() == f.first() && !not_null(t)) {
                            out.push(format!("alter table {name} alter column {} drop not null", f[2]));
                        }
                    }
                }
                // A not null of a column kept as its table leaves its parents is under their name:
                // given the target's, where either is the schema's, of no form Postgres gives one. One
                // a parent gives after is the parent's, whose name nothing reads.
                if joins_or_leaves(from, to) != (false, false) {
                    // Each with whether a parent gives it, whose not null is then the parent's, which
                    // no rename reaches.
                    let names = |o: &Object| -> BTreeMap<String, (String, bool)> {
                        o.extra.iter().filter_map(|l| {
                            let f: Vec<&str> = l.strip_prefix(TABLE_COLUMN)?.split(SEP).collect();
                            Some((f.first()?.to_string(), (f.get(4).filter(|n| !n.is_empty())?.to_string(), f.get(5) == Some(&"inherited"))))
                        }).collect()
                    };
                    let (was, will) = (names(from), names(to));
                    for (column, (old, _)) in &was {
                        if let Some((new, _)) = will.get(column).filter(|(n, held_after)| n != old && !*held_after && !(made_not_null(n) && made_not_null(old))) {
                            out.push(format!("alter table {name} rename constraint {old} to {new}"));
                        }
                    }
                }
                out.extend(columns_joined(from, to).into_iter().map(|(_, add)| add));
                out.extend(constraints_carried(from, to).2);
                if was != is {
                    if let Some((parent, bound)) = is.as_deref().and_then(split_qualified) {
                        out.extend(made_before_attach(from, to).into_iter().map(|(_, def, _)| def));
                        out.push(format!("alter table {parent} attach partition {name} {bound}"));
                    }
                }
                for parent in has.iter().filter(|p| !had.contains(p) || again.contains(p)) {
                    out.push(format!("alter table {name} inherit {parent}"));
                }
                if let Some(ty) = is_of.as_ref().filter(|_| was_of != is_of) {
                    out.push(format!("alter table {name} of {ty}"));
                }
                match (part(from, "persistence ").as_deref(), part(to, "persistence ").as_deref()) {
                    (Some("unlogged"), Some("logged")) => out.push(format!("alter table {name} set logged")),
                    (Some("logged"), Some("unlogged")) => out.push(format!("alter table {name} set unlogged")),
                    _ => {}
                }
                // Storage moves in place, rows rewritten into it, from Postgres 15 (a partitioned
                // table's, from 17); before, the table is created again.
                if let (Some(a), Some(b)) = (part(from, "access method "), part(to, "access method ")) {
                    if a != b {
                        let partitioned = part(to, "shape ").is_some_and(|s| s.contains("partition by"));
                        if self.version < if partitioned { 170000 } else { 150000 } {
                            return None;
                        }
                        out.push(format!("alter table {name} set access method {b}"));
                    }
                }
                let opts = |o: &Object| -> Vec<String> { part(o, "options ").unwrap_or_default().split(", ").filter(|s| !s.is_empty()).map(String::from).collect() };
                let (a, b) = (opts(from), opts(to));
                let reset: Vec<String> = a.iter().filter_map(|o| o.split('=').next()).filter(|k| !b.iter().any(|x| x.starts_with(&format!("{k}=")))).map(String::from).collect();
                if !reset.is_empty() {
                    out.push(format!("alter table {name} reset ({})", reset.join(", ")));
                }
                let set: Vec<&String> = b.iter().filter(|o| !a.contains(o)).collect();
                if !set.is_empty() {
                    out.push(format!("alter table {name} set ({})", set.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
                }
                Some(out)
            }
            Kind::Statistics if to.id.starts_with("publication ") => {
                // What a publication publishes changes in place, and so, on Postgres 19, does what a
                // publication of all tables or all sequences covers. Whether it covers all of either
                // or names its tables does not.
                let name = to.id.strip_prefix("publication ")?;
                let part = |o: &Object, what: &str| o.extra.iter().find_map(|l| l.strip_prefix(what)).map(String::from).unwrap_or_default();
                let mut out = Vec::new();
                // An EXCEPT the live publication names for another tool's table, which no file lists,
                // stays named.
                let unlisted_except = part(from, "unlisted except ");
                match (part(from, "all "), part(to, "all ")) {
                    (a, b) if a == b => {}
                    (a, b) if a.is_empty() || b.is_empty() => return None,
                    (_, b) if unlisted_except.is_empty() => out.push(format!("alter publication {name} set {b}")),
                    (_, b) => {
                        let b = if b.contains("all tables except (table ") { b.replacen("all tables except (table ", &format!("all tables except (table {unlisted_except}, "), 1) } else { b.replacen("all tables", &format!("all tables except (table {unlisted_except})"), 1) };
                        out.push(format!("alter publication {name} set {b}"));
                    }
                }
                match (part(from, "objects "), part(to, "objects ")) {
                    (a, b) if a == b => {}
                    (a, b) if b.is_empty() => out.push(format!("alter publication {name} drop {}", without_lists(&a))),
                    (_, b) => out.push(format!("alter publication {name} set {b}")),
                }
                if part(from, "with ") != part(to, "with ") {
                    let set = |o: &Object, option: &str| o.extra.iter().any(|l| l.starts_with("with ") && l.contains(option));
                    let root = set(to, "publish_via_partition_root = true");
                    // Named only where either side publishes generated columns, which a server older
                    // than Postgres 18 has no option for.
                    let generated = match (set(from, "publish_generated_columns = stored"), set(to, "publish_generated_columns = stored")) {
                        (_, true) => ", publish_generated_columns = stored",
                        (true, false) => ", publish_generated_columns = none",
                        (false, false) => "",
                    };
                    out.push(format!("alter publication {name} set (publish = {}, publish_via_partition_root = {root}{generated})", literal(&part(to, "publish "))));
                }
                Some(out)
            }
            Kind::Rls if to.id.starts_with("rls ") => {
                let name = to.id.strip_prefix("rls ")?;
                let has = |o: &Object, what: &str| o.def.split(' ').any(|w| w == what);
                let mut out = Vec::new();
                if has(from, "enable") != has(to, "enable") {
                    out.push(format!("alter table {name} {} row level security", if has(to, "enable") { "enable" } else { "disable" }));
                }
                if has(from, "force") != has(to, "force") {
                    out.push(format!("alter table {name} {} row level security", if has(to, "force") { "force" } else { "no force" }));
                }
                Some(out)
            }
            Kind::Comment | Kind::ColumnSetting => Some(to.create.clone()),
            // Dropping a check or foreign key to validate it would leave a DSQL commit with no
            // constraint. Only the NOT VALID suffix may differ, not the columns' link metadata.
            Kind::Constraint if self.dsql && from.extra.iter().any(|e| e == NOT_VALID) && !to.extra.iter().any(|e| e == NOT_VALID) => {
                let (def, extra) = from.def.rsplit_once(" NOT VALID")?;
                if !(extra.is_empty() || extra.starts_with("\n-- ")) || format!("{def}{extra}") != to.def {
                    return None;
                }
                let table = to.owner.as_deref()?.strip_prefix("table ")?;
                let name = super::last_written(&to.id);
                Some(vec![format!("alter table {table} validate constraint {name}")])
            }
            // A key whose index's storage parameters alone change sets them on the index.
            Kind::Constraint => {
                let part = |o: &Object, what: &str| o.extra.iter().find_map(|l| l.strip_prefix(what)).map(String::from);
                let index = part(to, INDEX_OF)?;
                let options = |o: &Object| -> Vec<String> { part(o, INDEX_OPTIONS).unwrap_or_default().split(", ").filter(|s| !s.is_empty()).map(String::from).collect() };
                let (a, b) = (options(from), options(to));
                let without = |o: &Object, opts: &[String]| if opts.is_empty() { o.def.clone() } else { o.def.replacen(&format!(" WITH ({})", opts.join(", ")), "", 1) };
                if part(from, INDEX_OF) != Some(index.clone()) || without(from, &a) != without(to, &b) {
                    return None;
                }
                let mut out = Vec::new();
                let reset: Vec<&str> = a.iter().filter_map(|o| o.split('=').next()).filter(|k| !b.iter().any(|x| x.split('=').next() == Some(k))).collect();
                if !reset.is_empty() {
                    out.push(format!("alter index {index} reset ({})", reset.join(", ")));
                }
                let set: Vec<&str> = b.iter().filter(|o| !a.contains(o)).map(|s| s.as_str()).collect();
                if !set.is_empty() {
                    out.push(format!("alter index {index} set ({})", set.join(", ")));
                }
                Some(out)
            }
            Kind::Index => {
                // An index of a partition, alone, is attached to its table's index in place.
                let attached = |o: &Object| o.extra.iter().find_map(|l| l.strip_prefix("attached to ")).map(String::from);
                let plain = |o: &Object| bare(&o.def).split("\nattached to ").next().unwrap_or_default().to_string();
                // Under an index the target has valid, the one made with it attaches it as it is made.
                match (attached(from), attached(to)) {
                    (None, Some(_)) if plain(from) == plain(to) && !to.extra.iter().any(|l| l == "attached by statement") => Some(vec![]),
                    (None, Some(parent)) if plain(from) == plain(to) => Some(vec![format!("alter index {parent} attach partition {}", to.id.strip_prefix("index ")?)]),
                    // One whose table is detached stands alone after, as the target has it.
                    (Some(_), None) if plain(from) == plain(to) => Some(vec![]),
                    _ => None,
                }
            }
            Kind::Trigger if to.id.starts_with("event trigger ") => {
                // Only whether it fires changes in place.
                let without = |o: &Object| bare(&o.def).rsplit_once(' ').map(|(d, _)| d.to_string()).unwrap_or_default();
                if without(from) != without(to) {
                    return None;
                }
                let name = to.id.strip_prefix("event trigger ")?;
                Some(vec![match to.extra.iter().find_map(|l| l.strip_prefix("enabled ")) {
                    Some("D") => format!("alter event trigger {name} disable"),
                    Some("R") => format!("alter event trigger {name} enable replica"),
                    Some("A") => format!("alter event trigger {name} enable always"),
                    _ => format!("alter event trigger {name} enable"),
                }])
            }
            // Dropping a trigger to make it again would leave a DSQL commit with none, and the rows
            // written then would miss it. A constraint trigger has no create or replace.
            Kind::Trigger if self.dsql => {
                let ((a, was), (b, enabled)) = (bare(&from.def).rsplit_once(' ')?, bare(&to.def).rsplit_once(' ')?);
                // A function its WHEN calls that takes another signature can stand beside the old one, where
                // the call fits both, only once the trigger lets the old one go.
                let (gone, come) = (|f: &&String| !to.deps.contains(*f), |f: &&String| !from.deps.contains(*f));
                let name = |f: &String| f.strip_prefix("function ").and_then(|f| f.split('(').next()).map(String::from);
                if from.deps.iter().filter(gone).filter_map(name).any(|f| to.deps.iter().filter(come).filter_map(name).any(|g| f == g)) {
                    return None;
                }
                let mut out = Vec::new();
                if a != b {
                    a.strip_prefix("CREATE TRIGGER ")?;
                    out.push(format!("CREATE OR REPLACE TRIGGER {}", b.strip_prefix("CREATE TRIGGER ")?));
                }
                // One replaced fires as a new one does, whatever it did before.
                if enabled != if a == b { was } else { "O" } {
                    let rest = to.id.strip_prefix("trigger ")?;
                    let name = super::last_written(rest);
                    let table = rest.strip_suffix(name.as_str())?.strip_suffix('.')?;
                    out.push(format!(
                        "alter table {table} {} trigger {name}",
                        match enabled {
                            "D" => "disable",
                            "R" => "enable replica",
                            "A" => "enable always",
                            _ => "enable",
                        }
                    ));
                }
                Some(out)
            }
            Kind::Rule => {
                // Only whether it fires changes in place.
                let (Some((a, _)), Some((b, enabled))) = (bare(&from.def).rsplit_once(' '), bare(&to.def).rsplit_once(' ')) else { return None };
                let rest = to.id.strip_prefix("rule ")?;
                let rule = super::last_written(rest);
                let table = rest.strip_suffix(rule.as_str())?.strip_suffix('.')?;
                (a == b).then(|| {
                    vec![match enabled {
                        "D" => format!("alter table {table} disable rule {rule}"),
                        "R" => format!("alter table {table} enable replica rule {rule}"),
                        "A" => format!("alter table {table} enable always rule {rule}"),
                        _ => format!("alter table {table} enable rule {rule}"),
                    }]
                })
            }
            Kind::Server if to.id.starts_with("foreign data wrapper ") => {
                let name = to.id.strip_prefix("foreign data wrapper ")?;
                let part = |o: &Object, what: &str| o.extra.iter().find_map(|l| l.strip_prefix(what)).unwrap_or_default().to_string();
                let mut changes = Vec::new();
                for what in ["handler", "validator"] {
                    let to_value = part(to, &format!("{what} "));
                    if part(from, &format!("{what} ")) != to_value {
                        changes.push(if to_value.is_empty() { format!("no {what}") } else { format!("{what} {to_value}") });
                    }
                }
                let options = |o: &Object| -> Vec<(String, String)> { serde_json::from_str(&part(o, "options ")).unwrap_or_default() };
                changes.extend(options_change(&options(from), &options(to)));
                Some(vec![format!("alter foreign data wrapper {name} {}", changes.join(" "))])
            }
            Kind::Function => {
                // Create or replace keeps a function whose result and arguments stay.
                let tail = |def: &str| def.rsplit_once("\n-- ").map(|(_, t)| t.to_string()).unwrap_or_default();
                if tail(&from.def) != tail(&to.def) || to.create.first().is_some_and(|c| c.starts_with("create aggregate")) {
                    return None;
                }
                Some(to.create.iter().map(|c| or_replace(c)).collect())
            }
            _ => None,
        }
    }
}

/// A column's id split into its table (`public.t`) and its name as written.
fn column_of(id: &str) -> Option<(String, String)> {
    let rest = id.strip_prefix("column ")?;
    let name = super::last_written(rest);
    Some((rest.strip_suffix(name.as_str())?.strip_suffix('.')?.to_string(), name))
}

/// The table a foreign key's definition references, as it writes it (`parents`, `public.parents`).
fn references(def: &str) -> Option<String> {
    let tokens = crate::sql::tokenize(def, Dialect::Postgres);
    let at = tokens.iter().position(|t| is_keyword(t) && t.text == "REFERENCES")?;
    let end = tokens[at + 1..].iter().position(|t| t.text == "(").map(|k| at + 1 + k)?;
    Some(def[tokens.get(at + 1)?.start..tokens[end - 1].end].to_string())
}

/// Whether a word of a definition the server wrote is a keyword, which it writes in capitals, and
/// not a name, which it writes in lowercase or quotes.
fn is_keyword(t: &crate::sql::Token) -> bool {
    t.kind == crate::sql::TokenKind::Word && t.text.bytes().any(|b| b.is_ascii_uppercase())
}

/// A name as the catalog holds it: a word folded to lowercase, a quoted name unquoted.
fn catalog_name(written: &str) -> String {
    match crate::sql::tokenize(written, Dialect::Postgres).first() {
        Some(t) => token_name(t).unwrap_or_default(),
        None => String::new(),
    }
}

fn token_name(t: &crate::sql::Token) -> Option<String> {
    use crate::sql::TokenKind::{Quoted, Word};
    match t.kind {
        Word => Some(t.text.to_ascii_lowercase()),
        Quoted => Some(t.text.get(1..t.text.len().saturating_sub(1)).unwrap_or_default().replace("\"\"", "\"")),
        _ => None,
    }
}

/// A key's or an index's definition (`PRIMARY KEY (id)`, `FOREIGN KEY (a) REFERENCES t(id)`,
/// `CREATE INDEX i ON public.t USING btree (a)`) once the server renames the columns of its own table
/// that `own` names, and of the table its foreign key references that `referenced` names (each by
/// its name as the catalog holds it, to the new one as written): the names in its column lists
/// follow. None where a renamed column's name is anywhere else in it (an expression, a predicate),
/// which this can't tell is that column.
fn renamed_key(def: &str, own: &BTreeMap<String, String>, referenced: Option<&BTreeMap<String, String>>) -> Option<String> {
    let unread = BTreeMap::new();
    use crate::sql::TokenKind::{Quoted, Symbol, Word};
    let tokens = crate::sql::tokenize(def, Dialect::Postgres);
    let symbol = |k: usize, s: &str| tokens.get(k).is_some_and(|t| t.kind == Symbol && t.text == s);
    // A keyword as the server writes it, in capitals: a name it writes is lowercase or quoted.
    let upper = |k: usize| tokens.get(k).filter(|t| is_keyword(t)).map(|t| t.text.clone()).unwrap_or_default();
    // Each column name of a list: its token, and the names it is renamed by.
    let mut columns: BTreeMap<usize, &BTreeMap<String, String>> = BTreeMap::new();
    let mut k = 0;
    let mut depth = 0;
    while k < tokens.len() {
        // Lists open only at the top, before a predicate: what is in parentheses or after WHERE is
        // an expression.
        if symbol(k, "(") || symbol(k, ")") {
            depth += if symbol(k, "(") { 1 } else { -1 };
            k += 1;
            continue;
        }
        if depth != 0 || upper(k) == "WHERE" {
            if depth == 0 {
                break;
            }
            k += 1;
            continue;
        }
        // Where a list of columns opens, and whose they are.
        let list = match upper(k).as_str() {
            "KEY" if matches!(upper(k.wrapping_sub(1)).as_str(), "PRIMARY" | "FOREIGN") && symbol(k + 1, "(") => Some((k + 1, own)),
            "INCLUDE" if symbol(k + 1, "(") => Some((k + 1, own)),
            "UNIQUE" => {
                let mut at = k + 1;
                if upper(at) == "NULLS" {
                    at += if upper(at + 1) == "NOT" { 3 } else { 2 };
                }
                symbol(at, "(").then_some((at, own))
            }
            // An index's (or an exclusion constraint's) elements, after its access method.
            "USING" if tokens.get(k + 1).is_some_and(|t| t.kind == Word) && symbol(k + 2, "(") => Some((k + 2, own)),
            "REFERENCES" => {
                let mut at = k + 1;
                while tokens.get(at).is_some_and(|t| matches!(t.kind, Word | Quoted)) && symbol(at + 1, ".") {
                    at += 2;
                }
                if symbol(at + 1, "(") && referenced.is_none() {
                    return None;
                }
                symbol(at + 1, "(").then_some((at + 1, referenced.unwrap_or(&unread)))
            }
            _ => None,
        };
        let Some((open, names)) = list else {
            k += 1;
            continue;
        };
        // Each element's column is its first name, or the one after PERIOD, unless it is a call.
        let mut depth = 0;
        let mut start = open + 1;
        let mut at = open;
        while at < tokens.len() {
            if symbol(at, "(") {
                depth += 1;
            } else if symbol(at, ")") || symbol(at, ",") {
                if depth == 1 {
                    let first = if upper(start) == "PERIOD" && at > start + 1 { start + 1 } else { start };
                    if first < at && matches!(tokens[first].kind, Word | Quoted) && !is_keyword(&tokens[first]) && !symbol(first + 1, "(") && !symbol(first + 1, ".") {
                        columns.insert(first, names);
                    }
                    start = at + 1;
                }
                if symbol(at, ")") {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            at += 1;
        }
        k = at + 1;
    }
    let mut out = String::with_capacity(def.len());
    let mut from = 0;
    for (k, t) in tokens.iter().enumerate() {
        let Some(name) = token_name(t).filter(|_| !is_keyword(t)) else { continue };
        match columns.get(&k) {
            Some(names) => {
                if let Some(new) = names.get(&name) {
                    out.push_str(&def[from..t.start]);
                    out.push_str(new);
                    from = t.end;
                }
            }
            None if own.contains_key(&name) || referenced.is_some_and(|r| r.contains_key(&name)) => return None,
            None => {}
        }
    }
    out.push_str(&def[from..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_do_block_is_quoted_by_a_tag_its_body_lacks() {
        assert_eq!(dollar_block("begin end"), "do $reylo$ begin end $reylo$");
        assert_eq!(dollar_block("select 'uses $reylo$ and $reylo1$'"), "do $reylo2$ select 'uses $reylo$ and $reylo1$' $reylo2$");
    }

    #[test]
    fn a_key_follows_its_renamed_columns() {
        let names = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> { pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect() };
        let none = names(&[]);
        assert_eq!(renamed_key("PRIMARY KEY (id)", &names(&[("id", "parent_id")]), Some(&none)).as_deref(), Some("PRIMARY KEY (parent_id)"));
        let fk = "FOREIGN KEY (parent_id) REFERENCES parents(id) ON DELETE CASCADE\n-- links uuid to uuid";
        assert_eq!(renamed_key(fk, &none, Some(&names(&[("id", "parent_id")]))).as_deref(), Some("FOREIGN KEY (parent_id) REFERENCES parents(parent_id) ON DELETE CASCADE\n-- links uuid to uuid"));
        // Each list is its own table's: the referencing column of the same name stays.
        assert_eq!(renamed_key("FOREIGN KEY (id) REFERENCES public.parents(id)", &none, Some(&names(&[("id", "x")]))).as_deref(), Some("FOREIGN KEY (id) REFERENCES public.parents(x)"));
        assert_eq!(renamed_key("UNIQUE NULLS NOT DISTINCT (\"Code\") INCLUDE (id)", &names(&[("Code", "\"Slug\"")]), Some(&none)).as_deref(), Some("UNIQUE NULLS NOT DISTINCT (\"Slug\") INCLUDE (id)"));
        assert_eq!(renamed_key("FOREIGN KEY (id, PERIOD valid_at) REFERENCES t(id, PERIOD valid_at)", &none, Some(&names(&[("valid_at", "during")]))).as_deref(), Some("FOREIGN KEY (id, PERIOD valid_at) REFERENCES t(id, PERIOD during)"));
        assert_eq!(renamed_key("CREATE INDEX i ON public.t USING btree (a DESC NULLS LAST) INCLUDE (b)", &names(&[("a", "c"), ("b", "d")]), Some(&none)).as_deref(), Some("CREATE INDEX i ON public.t USING btree (c DESC NULLS LAST) INCLUDE (d)"));
        // A renamed column anywhere else is left for the plan to make again.
        assert_eq!(renamed_key("CREATE INDEX i ON public.t USING btree (a) WHERE (a > 0)", &names(&[("a", "b")]), Some(&none)), None);
        assert_eq!(renamed_key("CREATE INDEX i ON public.t USING btree (lower(a))", &names(&[("a", "b")]), Some(&none)), None);
        assert_eq!(renamed_key("FOREIGN KEY (a, c) REFERENCES p(x) ON DELETE SET NULL (a)", &names(&[("a", "b")]), Some(&none)), None);
        // A foreign key to a table the plan doesn't read keeps its own.
        assert_eq!(renamed_key("FOREIGN KEY (id) REFERENCES ext.codes(id)", &names(&[("id", "code")]), None), None);
        assert_eq!(references("FOREIGN KEY (id) REFERENCES public.parents(id) ON DELETE CASCADE").as_deref(), Some("public.parents"));
        // A column named as a keyword is a name, and a keyword in an expression opens no list.
        assert_eq!(renamed_key("PRIMARY KEY (key)", &names(&[("key", "api_key")]), Some(&none)).as_deref(), Some("PRIMARY KEY (api_key)"));
        assert_eq!(renamed_key("CREATE INDEX i ON public.t USING btree (period DESC)", &names(&[("period", "p")]), Some(&none)).as_deref(), Some("CREATE INDEX i ON public.t USING btree (p DESC)"));
        assert_eq!(renamed_key("CREATE INDEX i ON public.t USING btree (c) WHERE include(a, a => 1)", &names(&[("a", "b")]), Some(&none)), None);
        assert_eq!(renamed_key("CREATE INDEX i ON public.t USING btree (c) WHERE (a > 0) INCLUDE (a)", &names(&[("a", "b")]), Some(&none)), None);
        assert_eq!(renamed_key("CHECK ((a > 0))", &names(&[("a", "b")]), Some(&none)), None);
    }

    #[test]
    fn holds_every_value_of_a_type_only_where_none_can_fail() {
        let strings: BTreeSet<String> = ["text", "character varying", "character", "citext"].iter().map(|s| s.to_string()).collect();
        let holds = |a: &str, b: &str| holds_every(a, b, &strings);
        for (a, b) in [
            ("character varying(10)", "character varying(20)"),
            ("character varying(10)", "text"),
            ("character varying(10)", "character varying"),
            ("integer", "text"),
            ("character(4)", "character(8)"),
            ("bit varying(4)", "bit varying"),
            ("numeric(10,2)", "numeric(12,2)"),
            ("numeric(10,2)", "numeric(11,3)"),
            ("numeric(10,2)", "numeric"),
            ("numeric(4)", "numeric(6,2)"),
            ("smallint", "integer"),
            ("integer", "bigint"),
            ("integer", "double precision"),
            ("real", "double precision"),
            ("integer", "numeric(10,0)"),
            ("bigint", "numeric"),
            ("timestamp(6) with time zone", "timestamp(0) with time zone"),
            ("interval", "interval day"),
            ("integer[]", "bigint[]"),
        ] {
            assert!(holds(a, b), "{a} to {b} refuses no value");
        }
        for (a, b) in [
            ("character varying(10)", "character varying(5)"),
            ("text", "character varying(5)"),
            ("character varying", "character varying(5)"),
            ("character(4)", "character varying(4)"),
            ("bit(4)", "bit(8)"),
            ("numeric(10,2)", "numeric(5,2)"),
            ("numeric(10,2)", "numeric(10,3)"),
            ("numeric", "numeric(10,2)"),
            ("bigint", "integer"),
            ("double precision", "real"),
            ("numeric", "double precision"),
            ("integer", "numeric(5,0)"),
            ("text", "integer"),
            ("json", "jsonb"),
            ("geometry(Point,4326)", "geometry(Point,3857)"),
            ("vector(3)", "vector(4)"),
            ("integer[]", "integer"),
        ] {
            assert!(!holds(a, b), "{a} to {b} may refuse a value");
        }
    }

    #[test]
    fn reads_a_column_definition_back() {
        let c = parse_column("character varying(20) collate public.\"C\" default 'x'::character varying not null");
        assert_eq!(c.ty, "character varying(20)");
        assert_eq!(c.collation.as_deref(), Some("public.\"C\""));
        assert_eq!(c.default.as_deref(), Some("'x'::character varying"));
        assert!(c.not_null);
        let i = parse_column("bigint generated always as identity not null");
        assert_eq!(i.identity.as_deref(), Some("generated always as identity"));
        let o = parse_column("integer generated by default as identity (increment by 10 minvalue -200 maxvalue 200) not null");
        assert_eq!(o.identity.as_deref(), Some("generated by default as identity (increment by 10 minvalue -200 maxvalue 200)"));
        assert_eq!(o.ty, "integer");
        let (kind, options) = identity_parts(o.identity.as_deref().unwrap());
        assert_eq!(kind, "by default");
        assert_eq!(options.get("increment by").map(String::as_str), Some("10"));
        assert_eq!(options.get("minvalue").map(String::as_str), Some("-200"));
    }

    #[test]
    fn finds_a_label_in_an_arrays_literal() {
        assert!(names_label("t\0v\0e[]\0'{b}'::e[]", "'b'"));
        assert!(names_label("default '{\"b,c\"}'::mood[]", "'b,c'"));
        assert!(!names_label("default '{\"b,c\"}'::mood[]", "'b'"));
        assert!(names_label("default '{\"it''s\"}'::mood[]", "'it''s'"));
        assert_eq!(array_elements(r#"{a, "b,c",{"d\"e",NULL}}"#), ["a", "b,c", "d\"e", "NULL"]);
        assert!(names_label("default '{a,\"b c\"}'::e[]", "'b c'"));
        assert!(!names_label("default '{ab}'::e[]", "'b'"));
        assert!(names_label("check (v <> 'b'::e)", "'b'"));
    }

    #[test]
    fn reads_a_list_of_literals_with_commas_in_them() {
        assert_eq!(literal_list("'a', 'b, c', 'it''s', 'd|e'"), vec!["'a'", "'b, c'", "'it''s'", "'d|e'"]);
    }

    #[test]
    fn a_value_made_an_array_narrows_as_its_element_does() {
        let alterer = PostgresAlterer { version: 180000, assignment: BTreeSet::new(), strings: BTreeSet::new(), explicit: BTreeSet::new(), types: Default::default(), constraints: Default::default(), dsql: false };
        let column = |def: &str| Object { id: "column public.t.c".into(), kind: Some(Kind::Column), def: def.into(), ..Object::default() };
        let narrows = |a: &str, b: &str| alterer.narrows(&column(a), &column(b));
        assert!(narrows("timestamp without time zone", "date[]").is_some_and(|w| w.contains("keeps only the date")));
        assert!(narrows("numeric", "numeric(5,1)[]").is_some_and(|w| w.contains("rounds to 1 decimal places")));
        assert!(narrows("numeric[]", "numeric(5,1)[]").is_some());
        assert_eq!(narrows("integer", "integer[]"), None);
        assert!(narrows("integer[]", "integer").is_some_and(|w| w.contains("first element")));
        assert_eq!(narrows("bytea", "bytea[]"), None);
    }

    #[test]
    fn a_type_without_its_modifier_is_the_one_pg_cast_names() {
        assert_eq!(unmodified("numeric(10,2)"), "numeric");
        assert_eq!(unmodified("public.geometry(Point,4326)"), "public.geometry");
        assert_eq!(unmodified("timestamp(3) with time zone"), "timestamp with time zone");
        assert_eq!(unmodified("interval day"), "interval");
        assert_eq!(unmodified("interval second(3)[]"), "interval[]");
        assert_eq!(unmodified("character varying(20)[]"), "character varying[]");
    }

    #[test]
    fn dsql_validates_an_existing_constraint_without_dropping_it() {
        let alterer = PostgresAlterer { version: 160000, assignment: BTreeSet::new(), strings: BTreeSet::new(), explicit: BTreeSet::new(), types: Default::default(), constraints: Default::default(), dsql: true };
        let constraint = |def: &str| Object {
            id: r#"constraint public.t."c.name""#.into(),
            owner: Some("table public.t".into()),
            kind: Some(Kind::Constraint),
            def: def.into(),
            ..Object::default()
        };
        for (def, extra) in [("CHECK ((n > 0))", ""), ("FOREIGN KEY (n) REFERENCES u(id)", "\n-- links integer to integer")] {
            let mut old = constraint(&format!("{def} NOT VALID{extra}"));
            old.extra.push(NOT_VALID.into());
            let new = constraint(&format!("{def}{extra}"));
            let sql = alterer.alter(&old, &new).unwrap();
            assert_eq!(crate::dsql::plan(&sql), [r#"alter table async public.t validate constraint "c.name""#]);
            assert_eq!(alterer.alter(&new, &old), None);
            assert_eq!(alterer.alter(&old, &constraint("CHECK ((n > 1))")), None);
        }
    }

    #[test]
    fn dsql_changes_a_trigger_without_dropping_it() {
        let alterer = |dsql| PostgresAlterer { version: 160000, assignment: BTreeSet::new(), strings: BTreeSet::new(), explicit: BTreeSet::new(), types: Default::default(), constraints: Default::default(), dsql };
        let trigger = |def: &str| Object { id: r#"trigger public.t."a.b""#.into(), kind: Some(Kind::Trigger), def: def.into(), ..Object::default() };
        let alter = |from: &str, to: &str| alterer(true).alter(&trigger(from), &trigger(to));
        let (insert, update) = (r#"CREATE TRIGGER "a.b" BEFORE INSERT ON public.t FOR EACH ROW EXECUTE FUNCTION f()"#, r#"CREATE TRIGGER "a.b" BEFORE UPDATE ON public.t FOR EACH ROW EXECUTE FUNCTION f()"#);
        let replaced = update.replacen("CREATE", "CREATE OR REPLACE", 1);
        let set = |how: &str| format!(r#"alter table public.t {how} trigger "a.b""#);
        assert_eq!(alter(&format!("{insert} O"), &format!("{update} O")), Some(vec![replaced.clone()]));
        // One off before is on once it's replaced, so only the target's own setting is written.
        assert_eq!(alter(&format!("{insert} D"), &format!("{update} O")), Some(vec![replaced.clone()]));
        assert_eq!(alter(&format!("{insert} D"), &format!("{update} D")), Some(vec![replaced, set("disable")]));
        for (from, to, how) in [("O", "D", "disable"), ("D", "O", "enable"), ("O", "A", "enable always"), ("A", "R", "enable replica")] {
            assert_eq!(alter(&format!("{insert} {from}"), &format!("{insert} {to}")), Some(vec![set(how)]));
        }
        // One whose condition calls a function under another signature is made again, and one that runs
        // another function isn't.
        let calling = |def: &str, function: &str| Object { deps: [format!("function public.{function}")].into_iter().collect(), ..trigger(&format!("{def} O{CALLS}public.{function}")) };
        assert_eq!(alterer(true).alter(&calling(insert, "g(integer)"), &calling(insert, "g(bigint)")), None);
        assert_eq!(alterer(true).alter(&calling(insert, "f()"), &calling(update, "h()")), Some(vec![update.replacen("CREATE", "CREATE OR REPLACE", 1)]));
        // Neither a constraint trigger, nor one that becomes or was one, can be replaced.
        let constraint = r#"CREATE CONSTRAINT TRIGGER "a.b" AFTER INSERT ON public.t FOR EACH ROW EXECUTE FUNCTION f()"#;
        for (from, to) in [(constraint, update), (insert, constraint), (constraint, &constraint.replace("INSERT", "UPDATE"))] {
            assert_eq!(alter(&format!("{from} O"), &format!("{to} O")), None);
        }
        assert_eq!(alter(&format!("{constraint} O"), &format!("{constraint} D")), Some(vec![set("disable")]));
        assert_eq!(alterer(false).alter(&trigger(&format!("{insert} O")), &trigger(&format!("{update} O"))), None);
    }

    #[test]
    fn a_sequence_moves_to_its_start_on_dsql_in_one_block_it_runs() {
        let (read, moved) = moved_to_start("'public.ticket_no'", "100", "5", "10", "100000", true);
        assert!(read.is_none());
        for refused in ["exception", "set_config", "current_setting", "lock table", "alter sequence"] {
            assert!(!moved.contains(refused), "DSQL refuses {refused}: {moved}");
        }
        assert!(moved.contains("perform setval(s, goal::bigint, false)"), "{moved}");
        let (read, moved) = moved_to_start("'public.ticket_no'", "100", "5", "10", "100000", false);
        assert!(read.is_some_and(|r| r.contains("lock table")) && moved.contains("restart with"));
    }

    #[test]
    fn a_type_change_with_no_cast_narrows_but_from_one_enum_to_another() {
        let pair = |s: &str, t: &str| (s.to_string(), t.to_string());
        let alterer = PostgresAlterer {
            version: 180000,
            assignment: [pair("integer", "bigint"), pair("numeric", "integer"), pair("real", "double precision"), pair("public.geometry", "public.geography")].into_iter().collect(),
            strings: ["text".to_string(), "character varying".to_string()].into_iter().collect(),
            explicit: [pair("integer", "bytea")].into_iter().collect(),
            types: Default::default(),
            constraints: Default::default(),
            dsql: false,
        };
        let typed = |id: &str, def: &str, extra: &[&str]| Object { id: id.into(), kind: Some(Kind::Type), def: def.into(), extra: extra.iter().map(|l| l.to_string()).collect(), ..Object::default() };
        let mut from = Schema::default();
        let mut to = Schema::default();
        for (s, extra) in [(&mut from, "base integer"), (&mut to, "base interval")] {
            for o in [
                typed("type public.a", "enum ('x')", &[]),
                typed("type public.b", "enum ('x', 'y')", &[]),
                typed("type public.cents", "domain not null", &["base numeric(10,2)"]),
                typed("type public.d", "domain not null", &[extra]),
                typed("type public.tags", "domain not null", &["base text[]"]),
                typed("type public.moods", "domain not null", &["base public.a[]"]),
            ] {
                s.objects.insert(o.id.clone(), o);
            }
        }
        alterer.know(&from, &to);
        let column = |def: &str| Object { id: "column public.t.c".into(), kind: Some(Kind::Column), def: def.into(), ..Object::default() };
        let narrows = |a: &str, b: &str| alterer.narrows(&column(a), &column(b));
        assert!(narrows("integer", "interval").is_some_and(|w| w.ends_with("which Postgres has no cast for")));
        assert!(narrows("uuid", "bytea").is_some_and(|w| w.ends_with("which Postgres has no cast for")));
        assert!(narrows("integer", "interval[]").is_some_and(|w| w.ends_with("which Postgres has no cast for")));
        assert_eq!(narrows("public.a", "public.b"), None);
        assert_eq!(narrows("public.a[]", "public.b[]"), None);
        assert_eq!(narrows("integer", "bytea"), None);
        assert_eq!(narrows("integer", "bigint"), None);
        assert_eq!(narrows("public.geometry(Point,4326)", "public.geometry(Point,3857)"), None);
        assert_eq!(narrows("public.geometry(Point,4326)", "public.geography(Point,4326)"), None);
        assert_eq!(narrows("interval", "interval day"), Some("changes from interval to interval day, which keeps only the day of each interval".to_string()));
        assert!(narrows("public.cents", "integer").is_some_and(|w| w.ends_with("which rounds to whole numbers")));
        assert!(narrows("time(6) with time zone", "time(6) without time zone").is_some_and(|w| w.ends_with("which keeps the local time, not its offset")));
        assert_eq!(alterer.conversion("public.geometry(Point,4326)", "public.geometry(Point,3857)"), Conversion::Assigned);
        assert_eq!(alterer.conversion("public.cents", "integer"), Conversion::Assigned);
        assert_eq!(alterer.conversion("public.a", "public.b"), Conversion::Text);
        // A domain over an array is an array.
        assert_eq!(alterer.conversion("public.tags", "text[]"), Conversion::Assigned);
        assert_eq!(narrows("public.tags", "text[]"), None);
        assert_eq!(narrows("text[]", "public.tags"), None);
        assert!(narrows("public.tags", "text").is_some_and(|w| w.contains("first element")));
        assert_eq!(narrows("public.moods", "public.b[]"), None);
        // A domain's base type changing converts its columns as their own type would.
        let mut d_from = from.objects["type public.d"].clone();
        let mut d_to = to.objects["type public.d"].clone();
        // Its own columns, a domain over it's, and a composite type's with an attribute of it.
        for d in [&mut d_from, &mut d_to] {
            d.extra.push(format!("{COLUMNS_OF}public.t{SEP}c{SEP}public.d{SEP}"));
            d.extra.push(format!("{DOMAIN}public.child{SEP}create domain public.child as public.d{SEP}{SEP}public.t{SEP}e{SEP}public.child{SEP}"));
            d.extra.push(format!("{ATTRIBUTE}public.job{SEP}wait{SEP}public.d{SEP}public.q{SEP}j{SEP}public.job{SEP}"));
        }
        let why = |c: &str| (format!("column {c}"), "changes from integer to interval with its domain public.d, which Postgres has no cast for".to_string());
        assert_eq!(alterer.narrows_columns(&d_from, &d_to), vec![why("public.t.c"), why("public.t.e"), why("public.q.j")]);
        // A cast the server has converts the domain's own columns, but a composite's go through its text.
        let b = d_to.extra.iter().position(|l| l.starts_with("base ")).unwrap();
        d_to.extra[b] = "base bytea".into();
        assert_eq!(alterer.narrows_columns(&d_from, &d_to), vec![("column public.q.j".to_string(), "changes from integer to bytea with its domain public.d, which converts each value through its text".to_string())]);
        // A widening whose text the wider type reads exactly goes through text intact.
        d_to.extra[b] = "base bigint".into();
        assert_eq!(alterer.narrows_columns(&d_from, &d_to), vec![]);
        // But not to a type with a length or a scale.
        d_from.extra[b] = "base text".into();
        d_to.extra[b] = "base character varying(3)".into();
        assert_eq!(alterer.narrows_columns(&d_from, &d_to).len(), 1);
        d_to.extra[b] = "base character varying".into();
        assert_eq!(alterer.narrows_columns(&d_from, &d_to), vec![]);
        // And a real's shortest decimal isn't the double it widens to.
        d_from.extra[b] = "base real".into();
        d_to.extra[b] = "base double precision".into();
        assert_eq!(alterer.narrows_columns(&d_from, &d_to).len(), 1);
        // But not one between types of their own text forms (PostGIS's geometry to geography).
        d_from.extra[b] = "base public.geometry".into();
        d_to.extra[b] = "base public.geography".into();
        assert_eq!(alterer.narrows_columns(&d_from, &d_to), vec![("column public.q.j".to_string(), "changes from public.geometry to public.geography with its domain public.d, which converts each value through its text".to_string())]);
        d_from.extra[b] = "base integer".into();
        // Nor from one enum to another, by their labels.
        d_from.extra[b] = "base public.a".into();
        d_to.extra[b] = "base public.b".into();
        assert_eq!(alterer.narrows_columns(&d_from, &d_to), vec![]);
        // But not from one enum to an array of another.
        d_to.extra[b] = "base public.b[]".into();
        assert_eq!(alterer.narrows_columns(&d_from, &d_to).len(), 3);
        // A new modifier converts its own columns in assignment, but a composite's through text,
        // which reads the old text with the new modifier's cuts (`12345` as `numeric(5,-2)`).
        d_from.extra[b] = "base numeric(10,2)".into();
        d_to.extra[b] = "base numeric(12,2)".into();
        assert_eq!(alterer.narrows_columns(&d_from, &d_to).len(), 1);
        d_to.extra[b] = "base numeric".into();
        assert_eq!(alterer.narrows_columns(&d_from, &d_to), vec![]);
    }
}
