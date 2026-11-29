//! The errors a statement may raise, where the engine sees every piece of code it runs: the type
//! of `.try()`'s error, narrowed for the statement (wiki/run-safe.md).
//!
//! A statement is closed where it runs only its database's own code: no trigger, no rule, no
//! function or operator a user or an extension defined, in the statement or in anything it sets
//! off (a default, a check, a policy, a view, a foreign key's action), and a server no newer than
//! the run time's list of codes. Every error such a statement raises is one its database defines,
//! and an error about a constraint names one of the constraints the statement writes through. A
//! statement that is not closed is not narrowed: a trigger may raise any code with any name.

use serde::Serialize;
use std::collections::BTreeMap;

/// By the error's code (Postgres's SQLSTATE, MySQL's error name, SQLite's result code's name), each
/// field the error names and the names it may hold, sorted. A code with no entry may still be
/// raised, with names the type does not narrow.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(transparent)]
pub struct Errors(pub BTreeMap<String, BTreeMap<String, Vec<String>>>);

impl Errors {
    /// `name` among the names `field` of an error `code` may hold.
    pub fn add(&mut self, code: &str, field: &str, name: &str) {
        let names = self.0.entry(code.to_string()).or_default().entry(field.to_string()).or_default();
        if let Err(at) = names.binary_search_by(|n| n.as_str().cmp(name)) {
            names.insert(at, name.to_string());
        }
    }
}

/// What a statement does beside the rows it reads and writes, as its database's engine reads it off
/// the statement's parse ([`crate::api::Analysis::does`]): what decides whether it is closed, whether
/// it writes nothing, and its capabilities, which are read after the analysis. A statement the
/// engine could not read so has none, and each of those takes the most a statement may do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Does {
    /// Each function it calls that is none of the database's own the engine lists, as written: a
    /// user's, a loadable one or a built-in the engine does not know, any of which may run anything.
    pub unlisted: Vec<String>,
    /// Whether it locks the rows it reads (`FOR UPDATE`, `FOR SHARE`).
    pub locks: bool,
    /// Whether a row it writes may change a key another table's foreign key refers to: an UPDATE
    /// or a DELETE may, and an INSERT only through an upsert's update or as a REPLACE, which deletes.
    pub cascades: bool,
    /// Whether it leaves state on the session: a variable it sets, a lock it takes.
    pub session: bool,
    /// Whether it reaches past the connection and the data: a file it reads or writes, a setting of
    /// the server's.
    pub external: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_kept_once_and_sorted() {
        let mut errors = Errors::default();
        errors.add("23505", "constraint", "users_pkey");
        errors.add("23505", "constraint", "users_email_key");
        errors.add("23505", "constraint", "users_pkey");
        errors.add("23505", "table", "users");
        assert_eq!(serde_json::to_value(&errors).unwrap(), serde_json::json!({ "23505": { "constraint": ["users_email_key", "users_pkey"], "table": ["users"] } }));
    }
}
