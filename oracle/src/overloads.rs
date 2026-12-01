//! Every built-in overload of the operators, functions and casts the Postgres rules read, held to
//! `oracle/overloads.txt`.
//!
//! A rule reads a built-in by its name, or a cast by its target type, and says what holds of every
//! overload of it: `+` answers for every pair of non-null operands, `lower` is NULL only for a NULL
//! argument. One overload that breaks the claim makes the rule unsound for it (`path + path` is
//! NULL where a path is closed), and a new Postgres release can add one. The file lists every
//! overload, with what it was checked by at its top, and each one's result type and strictness, so
//! that a release that changes one shows too. A run on a server with an overload the file does not list fails, so a
//! new one is read against the rules before they trust it. A line's note after `#` says how the rules
//! handle an overload the claim of its name does not hold for. `--bless` adds the server's missing
//! overloads to the file noted `unchecked`, which fails every run until the note is replaced.

use reylo_engine::engines::postgres::infer;
use std::collections::BTreeMap;
use std::fs;
use tokio_postgres::Client;

const FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/overloads.txt");

/// The note `--bless` gives a line it adds, which fails a run until the overload is read against
/// the rules and the note replaced or removed.
const UNCHECKED: &str = "unchecked";

/// One line per built-in overload of the names, with what a change to it would change for the
/// rules: `operator <name> (<left>, <right>) returns <type>`, a prefix operator's with its one
/// operand; `function <name>(<arguments>) returns [setof] <type>`, an aggregate's or a window
/// function's said so; and `cast <source> as <target>` with how it converts, for every cast to a
/// built-in type, since the rules trust a cast to any type of `pg_catalog`. A routine that is not
/// strict says so.
const QUERY: &str = "SELECT 'operator ' || o.oprname::pg_catalog.text || ' (' || CASE WHEN o.oprleft OPERATOR(pg_catalog.=) 0 THEN '' \
    ELSE pg_catalog.format_type(o.oprleft, NULL) || ', ' END || pg_catalog.format_type(o.oprright, NULL) || ') returns ' || pg_catalog.format_type(o.oprresult, NULL) \
    || CASE WHEN p.proisstrict THEN '' ELSE ', not strict' END \
    FROM pg_catalog.pg_operator o JOIN pg_catalog.pg_proc p ON p.oid OPERATOR(pg_catalog.=) o.oprcode \
    WHERE o.oid OPERATOR(pg_catalog.<) 16384 AND o.oprname::pg_catalog.text OPERATOR(pg_catalog.=) ANY ($1::pg_catalog.text[]) \
    UNION SELECT 'function ' || p.proname::pg_catalog.text || '(' || pg_catalog.oidvectortypes(p.proargtypes) || ') returns ' \
    || CASE WHEN p.proretset THEN 'setof ' ELSE '' END || pg_catalog.format_type(p.prorettype, NULL) \
    || CASE p.prokind WHEN 'a' THEN ', aggregate' WHEN 'w' THEN ', window' ELSE '' END || CASE WHEN p.proisstrict THEN '' ELSE ', not strict' END \
    FROM pg_catalog.pg_proc p WHERE p.oid OPERATOR(pg_catalog.<) 16384 AND p.proname::pg_catalog.text OPERATOR(pg_catalog.=) ANY ($2::pg_catalog.text[]) \
    UNION SELECT 'cast ' || pg_catalog.format_type(c.castsource, NULL) || ' as ' || pg_catalog.format_type(c.casttarget, NULL) \
    || CASE c.castmethod WHEN 'f' THEN ' by ' || f.proname::pg_catalog.text || CASE WHEN f.proisstrict THEN '' ELSE ', not strict' END WHEN 'i' THEN ' by input and output' ELSE ' unchanged' END \
    FROM pg_catalog.pg_cast c JOIN pg_catalog.pg_type t ON t.oid OPERATOR(pg_catalog.=) c.casttarget LEFT JOIN pg_catalog.pg_proc f ON f.oid OPERATOR(pg_catalog.=) c.castfunc \
    WHERE c.oid OPERATOR(pg_catalog.<) 16384 AND t.typnamespace OPERATOR(pg_catalog.=) 11";

/// Hold the server's overloads to the file, or with `bless` add the missing ones to it noted
/// unchecked. False where the server has one the file does not list, or one it notes unchecked.
pub async fn check(client: &Client, bless: bool) -> Result<bool, String> {
    let operators: Vec<String> = infer::postgres_operator_names().into_iter().map(String::from).collect();
    let functions: Vec<String> = infer::postgres_function_names().into_iter().map(String::from).collect();
    let rows = client.query(QUERY, &[&operators, &functions]).await.map_err(|e| format!("overloads: {e}"))?;
    let server: Vec<String> = rows.iter().map(|row| row.get::<_, String>(0)).collect();
    let text = fs::read_to_string(FILE).unwrap_or_default();
    let verdict = judge(&server, &text, bless);
    if let Some(blessed) = &verdict.blessed {
        fs::write(FILE, blessed).map_err(|e| format!("overloads.txt: {e}"))?;
        println!("overloads: {} added to oracle/overloads.txt as unchecked", verdict.added);
    }
    if verdict.missing.is_empty() && verdict.unchecked.is_empty() {
        println!("overloads: {} on this server, every one listed in oracle/overloads.txt", server.len());
        return Ok(true);
    }
    if !verdict.missing.is_empty() {
        println!("overloads: FAILED: {} built-in overload(s) of what the rules read are in no line of oracle/overloads.txt. Read each against what the rules claim of its name, then add it (`--bless` adds it as unchecked):", verdict.missing.len());
        for overload in &verdict.missing {
            println!("  {overload}");
        }
    }
    if !verdict.unchecked.is_empty() {
        println!("overloads: FAILED: {} built-in overload(s) of what the rules read are unchecked in oracle/overloads.txt. Read each against what the rules claim of its name, then replace its note:", verdict.unchecked.len());
        for overload in &verdict.unchecked {
            println!("  {overload}");
        }
    }
    Ok(false)
}

/// What a run makes of the server's overloads and the file.
#[derive(Debug, Default, PartialEq)]
struct Verdict {
    /// The server's overloads the file does not list, which fail the run (none under `--bless`).
    missing: Vec<String>,
    /// The server's overloads the file notes unchecked, which fail the run.
    unchecked: Vec<String>,
    /// How many `--bless` added, and the file it writes.
    added: usize,
    blessed: Option<String>,
}

fn judge(server: &[String], text: &str, bless: bool) -> Verdict {
    let (header, mut lines) = read(text);
    let mut missing: Vec<String> = server.iter().filter(|o| !lines.contains_key(*o)).cloned().collect();
    let mut verdict = Verdict::default();
    if bless && !missing.is_empty() {
        for overload in missing.drain(..) {
            lines.insert(overload, UNCHECKED.to_string());
            verdict.added += 1;
        }
        let body: Vec<String> = lines.iter().map(|(overload, note)| if note.is_empty() { overload.clone() } else { format!("{overload}  # {note}") }).collect();
        verdict.blessed = Some(format!("{}{}\n", header, body.join("\n")));
    }
    verdict.unchecked = server.iter().filter(|o| lines.get(*o).is_some_and(|note| note.trim_start().starts_with(UNCHECKED))).cloned().collect();
    verdict.missing = missing;
    verdict
}

/// The file's comment lines at its top, and each overload it lists with its note.
fn read(text: &str) -> (String, BTreeMap<String, String>) {
    let mut header = String::new();
    let mut lines = BTreeMap::new();
    for line in text.lines() {
        if line.starts_with('#') && lines.is_empty() {
            header.push_str(line);
            header.push('\n');
        } else if !line.trim().is_empty() {
            let (overload, note) = line.split_once("  # ").unwrap_or((line, ""));
            lines.insert(overload.trim_end().to_string(), note.to_string());
        }
    }
    (header, lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_its_overload_and_its_note() {
        let (header, lines) = read("# about\n\noperator + (path, path)  # NULL where a path is closed\nfunction lower(text)\n");
        assert_eq!(header, "# about\n");
        assert_eq!(lines.get("operator + (path, path)").map(String::as_str), Some("NULL where a path is closed"));
        assert_eq!(lines.get("function lower(text)").map(String::as_str), Some(""));
    }

    #[test]
    fn a_missing_or_unchecked_overload_fails_and_bless_adds_it_unchecked() {
        let file = "# about\noperator + (path, path) returns path  # NULL where a path is closed\nfunction lower(text) returns text\n";
        let server = |lines: &[&str]| lines.iter().map(|l| l.to_string()).collect::<Vec<_>>();
        let known = server(&["operator + (path, path) returns path", "function lower(text) returns text"]);
        assert_eq!(judge(&known, file, false), Verdict::default());
        // A release's new overload fails the run, and a blessed one fails it still until it is read.
        let newer = server(&["function lower(text) returns text", "function lower(citext) returns text"]);
        assert_eq!(judge(&newer, file, false).missing, ["function lower(citext) returns text"]);
        let blessed = judge(&newer, file, true);
        assert!(blessed.missing.is_empty() && blessed.unchecked == ["function lower(citext) returns text"] && blessed.added == 1);
        let written = blessed.blessed.expect("a file");
        assert!(written.starts_with("# about\n") && written.contains("function lower(citext) returns text  # unchecked\n"));
        assert_eq!(judge(&newer, &written, false).unchecked, ["function lower(citext) returns text"]);
        assert_eq!(judge(&newer, &written.replace("  # unchecked", ""), false), Verdict::default());
        // An overload only another server has is no failure here.
        assert_eq!(judge(&known[..1], file, false), Verdict::default());
    }
}
