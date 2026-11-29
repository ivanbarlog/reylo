//! What ClickHouse's own query tree says of a statement (`EXPLAIN QUERY TREE`, a node a line, two
//! spaces a level), read node by node ([`Tree`]): how many rows it returns, which of the values a
//! write gives its columns depend on a parameter, what its `SETTINGS` set, and, of the tree the
//! server builds before it reads any name (`run_passes = 0`), which items of its select list name
//! their column.
//!
//! How many rows: ClickHouse enforces no unique key, a primary key being a sort key, so no
//! `WHERE id = …` bounds a result. Two things do:
//!
//! - `LIMIT 1`, written as a number, which the tree gives as a constant with nothing under it: at
//!   most one row. A limit the server folded from an expression is none the statement fixes: a
//!   parameter's stand-in is one, and so is a subquery's answer, computed as the tree is built.
//!   `WITH TIES` lifts the bound, and a set operation's root is no query.
//! - An aggregate with no `GROUP BY`: one row, whatever it reads, an empty input included. The
//!   tree is what tells it from an aggregate grouped by nothing (`GROUP BY ()`) or by a constant,
//!   which returns no row over an empty input, and from a view that aggregates, which the tree
//!   leaves a table. An `arrayJoin` after the aggregation makes several rows of the one, and so
//!   does a `WITH FILL`, so neither is bounded. A `HAVING`, a `QUALIFY`, an `OFFSET`, a `LIMIT`
//!   or a `LIMIT BY` may drop the row, and so may a `SETTINGS` clause that names a setting which
//!   drops rows (`empty_result_for_aggregation_by_empty_set`, `limit`, `offset`,
//!   `additional_result_filter`): at most one row. One that names `distributed_group_by_no_merge`
//!   leaves each shard's rows unmerged, and bounds nothing.
//!
//! The tree's text is the server's to change, so what is not recognized proves nothing, and a
//! tree that does not read as one ([`Tree::read`]) proves nothing at all.
//!
//! A parameter is written into what the server is asked as a stand-in of the engine's own, whose
//! type's name carries a comment that numbers the placeholder (`CAST(1, 'UInt8 /*reylo 3*/')`,
//! [`mark`]): the tree writes the text as a constant, which no other node of the tree is, so a
//! user's own `materialize(x)` or `CAST(x, 'UInt8')` is no parameter. Which columns of a SELECT
//! hold values that depend on a parameter ([`flows`]) is what a write is held by: there, what is
//! not recognized depends on one, and so does every column where a stand-in the engine wrote is
//! nowhere in the tree.

use std::collections::{HashMap, HashSet};

/// The comment the engine writes after a type's name in each stand-in of the placeholder numbered
/// `k`: the server reads past it, and the tree writes it as it is.
pub fn mark(k: usize) -> String {
    format!(" /*reylo {k}*/")
}

/// What a column's values depend on, of the statement's parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flow {
    /// The type of each parameter the values are computed from.
    pub of: Vec<String>,
    /// Whether they may be computed from one the tree does not place: a source the engine does
    /// not know, a table function's rows, a row a WITH FILL adds, a stand-in the server folded away.
    pub unknown: bool,
}

impl Flow {
    /// Whether the values depend on a parameter at all.
    pub fn depends(&self) -> bool {
        self.unknown || !self.of.is_empty()
    }
}

/// What a value is computed from, where it is one of them or is computed from them with
/// arithmetic alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Operands {
    /// The type of each parameter among them.
    pub parameters: Vec<String>,
    /// The type of each other one: a column's, a constant's.
    pub others: Vec<String>,
}

/// One of the values a choice between values may be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    /// A text the statement writes, with no escape in it.
    Text(String),
    /// A NULL the statement writes.
    Null,
    /// Any value of a type, by the type's name: a column's, or what a function computes.
    Typed(String),
}

/// What a query tree proves of the statement's row count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Rows {
    /// The statement's own `LIMIT` is the constant 1 or 0, with no ties, or the statement is an
    /// aggregate with no `GROUP BY` whose row nothing multiplies.
    pub at_most_one: bool,
    /// The statement is one aggregate with no `GROUP BY`, and nothing after it drops or adds a row.
    pub one: bool,
    /// The statement is an aggregate with no `GROUP BY` whose row nothing multiplies: what bounds it.
    pub aggregate: bool,
}

/// What an item of a select list is, as the server parses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    /// Any number of columns: a `*`, a table's, a `COLUMNS('…')` matcher, a tuple `untuple` spreads.
    Star,
    /// A column the item names: an alias, or a column read as it is.
    Named,
    /// An expression with no alias, which the server names by its text.
    Unnamed,
}

fn indent(line: &str) -> usize {
    line.len() - line.trim_start_matches(' ').len()
}

/// The `name=value` pairs a `SETTINGS` node writes, each value as far as its first space: the
/// tree writes a text as it is, so a pair may be one a text holds, which only adds a setting.
fn pairs(settings: &str) -> impl Iterator<Item = (&str, &str)> {
    settings.split_whitespace().filter_map(|pair| pair.split_once('='))
}

/// The fields of a node's line that only the server writes, `key: value` after its id: of the
/// root query and of a sort, whose lines hold no name or text of the statement's.
fn fields(text: &str) -> Vec<(&str, &str)> {
    text.split(", ").skip(1).filter_map(|field| field.split_once(": ")).collect()
}

/// A function node's name and its kind (`ordinary`, `aggregate`): the fields after its id and
/// any alias.
fn function(text: &str) -> Option<(&str, Option<&str>)> {
    let mut rest = text.strip_prefix("FUNCTION id: ")?.split_once("function_name: ")?.1.split(", ");
    let name = rest.next()?;
    Some((name, rest.next().and_then(|kind| kind.strip_prefix("function_type: "))))
}

/// The whole number a `CONSTANT` node holds, as `constant_value: UInt64_1` writes it.
fn constant(line: &str) -> Option<u64> {
    let node = line.trim_start();
    if !node.starts_with("CONSTANT ") {
        return None;
    }
    let value = node.split("constant_value: ").nth(1)?.split(',').next()?;
    let (ty, digits) = value.rsplit_once('_')?;
    (ty.starts_with("UInt") || ty.starts_with("Int")).then(|| digits.parse().ok()).flatten()
}

/// Why a statement's result is one Reylo does not read whole, where the tree shows it: the
/// totals of `WITH TOTALS` come beside the rows, in a part of the result that the rows' format
/// leaves out, and a `SETTINGS` clause of the statement's own that changes how a result is
/// written outranks what the run time asks for. Read off the root's line and its `SETTINGS` line,
/// a level under it, whether or not the rest reads as a tree: this refuses, so it reads what it can.
pub fn unread(lines: &[&str]) -> Option<String> {
    let root = lines.first().filter(|l| l.starts_with("QUERY id: "))?;
    if fields(root).contains(&("is_group_by_with_totals", "1")) {
        return Some("WITH TOTALS returns its totals beside the rows, and a typed result is its rows alone: write WITH ROLLUP, whose totals are rows, or select the totals in a statement of their own.".to_string());
    }
    // The top query's own settings: `SETTINGS a=1 b=x`, a level under the root.
    let settings = lines.iter().find_map(|l| l.strip_prefix("  SETTINGS "))?;
    let set = |name: &str| pairs(settings).any(|(key, value)| key == name && value != "0");
    ["output_format_binary_encode_types_in_binary_format", "extremes"]
        .into_iter()
        .find(|name| set(name))
        .map(|name| format!("The statement's SETTINGS turns on {name}, which changes what a result holds beside its rows, and Reylo reads rows alone: take the setting out."))
}

/// The settings that may drop the one row an aggregate returns, which a `SETTINGS` clause names
/// as the session's own are read (`ROW_SETTINGS`).
const DROPS: [&str; 4] = ["empty_result_for_aggregation_by_empty_set", "limit", "offset", "additional_result_filter"];

/// The setting that has each shard of a distributed table answer for itself: a row for each, of an
/// aggregate or within a limit.
pub const UNMERGED: &str = "distributed_group_by_no_merge";

/// What the tree's lines prove.
pub fn rows(lines: &[&str]) -> Rows {
    let Some(tree) = Tree::read(lines, &[]).filter(|tree| tree.kind(0) == "QUERY") else { return Rows::default() };
    let nodes: Vec<usize> = (0..tree.nodes.len()).filter(|&i| !tree.names[i]).collect();
    // A setting a SETTINGS clause names, the statement's own or a subquery's.
    let set = |names: &[&str]| nodes.iter().filter_map(|&i| tree.nodes[i].1.strip_prefix("SETTINGS ")).flat_map(pairs).any(|(name, _)| names.contains(&name));
    if set(&[UNMERGED]) {
        return Rows::default();
    }
    let root = fields(tree.nodes[0].1);
    let section = |name: &str| tree.section(0, name);
    let ties = root.contains(&("is_limit_with_ties", "1"));
    // The LIMIT's first line is its value; under it, the expression it was folded from, where it
    // was: a value with nothing under it is a number the statement writes.
    let limit = match section("LIMIT") {
        None => Some(None),
        Some(at) => (tree.end(at) == at + 2).then(|| constant(tree.nodes[at + 1].1)).flatten().map(Some),
    };
    let settings = set(&DROPS);
    let grouped = root.iter().any(|(key, _)| key.starts_with("is_group_by") || *key == "group_by_type") || section("GROUP BY").is_some();
    let dropped = ["HAVING", "QUALIFY", "OFFSET", "LIMIT BY", "LIMIT BY LIMIT"].iter().any(|s| section(s).is_some());
    let filled = nodes.iter().any(|&i| tree.filled(i));
    let aggregated = section("PROJECTION").is_some_and(|at| tree.own(at).into_iter().any(|i| function(tree.nodes[i].1).is_some_and(|(_, kind)| kind == Some("aggregate"))));
    // An arrayJoin in what the statement computes after it aggregates; one in what it reads, its
    // tables and its WHERE, multiplies the rows the aggregate takes in.
    let multiplied = tree.children(0).into_iter().filter(|&s| !matches!(tree.nodes[s].1, "JOIN TREE" | "WHERE" | "PREWHERE")).any(|s| tree.own(s).into_iter().any(|i| function(tree.nodes[i].1).is_some_and(|(name, _)| name == "arrayJoin")));
    let aggregate = aggregated && !multiplied && !grouped && !filled;
    let at_most_one = aggregate || (!ties && matches!(limit, Some(Some(0 | 1))));
    let kept = matches!(limit, Some(None)) || matches!(limit, Some(Some(n)) if n >= 1);
    let one = aggregate && !dropped && !settings && !ties && kept;
    Rows { at_most_one, one, aggregate }
}

/// The server's tree of a SELECT, a node a line: how far in it stands, and its text.
struct Tree<'a> {
    nodes: Vec<(usize, &'a str)>,
    /// Where the node of each id is first written: one that stands in several places is written whole at each.
    ids: HashMap<&'a str, usize>,
    /// The lines that are a query's column names, and no nodes.
    names: Vec<bool>,
    /// The type of each placeholder the statement's stand-ins number.
    types: &'a [String],
}

/// A `COLUMN` node's name, its type, and the id of the node its values come from.
fn column(text: &str) -> Option<(&str, &str, &str)> {
    let rest = text.strip_prefix("COLUMN id: ")?;
    let (rest, source) = rest.rsplit_once(", source_id: ")?;
    let (rest, ty) = rest.rsplit_once(", result_type: ")?;
    Some((rest.split_once("column_name: ")?.1, ty, source))
}

impl<'a> Tree<'a> {
    /// The tree the lines are, where they are one. A name or a text with a line break in it
    /// parts its node's line, and what stands under the rest of the line would be read as
    /// under nothing, or as a node the query does not have. So every line is a level under one
    /// before it, each list has the nodes it counts, and each query its columns once, as many
    /// as it computes.
    fn read(lines: &[&'a str], types: &'a [String]) -> Option<Tree<'a>> {
        let placed = |(i, line): (usize, &&str)| match i {
            0 => indent(line) == 0,
            _ => indent(line) > 0 && indent(line) % 2 == 0 && indent(line) <= indent(lines[i - 1]) + 2,
        };
        if lines.is_empty() || !lines.iter().enumerate().all(placed) {
            return None;
        }
        let tree = Tree::of(lines, types);
        let counted = |i: usize| match tree.nodes[i].1.rsplit_once("nodes: ").map(|(_, count)| count.parse::<usize>()) {
            Some(Ok(count)) => count == tree.children(i).len(),
            _ => false,
        };
        let once = |i: usize| {
            let sections = |name: &str| tree.children(i).into_iter().filter(|&child| tree.nodes[child].1 == name).count();
            sections("PROJECTION") <= 1 && sections("PROJECTION COLUMNS") <= 1 && tree.columns(i).is_none_or(|columns| tree.listed(i, "PROJECTION").is_some_and(|items| items.len() == columns.len()))
        };
        let sound = (0..tree.nodes.len()).filter(|&i| !tree.names[i]).all(|i| match tree.kind(i) {
            "LIST" => counted(i),
            "QUERY" => once(i),
            _ => true,
        });
        sound.then_some(tree)
    }

    fn of(lines: &[&'a str], types: &'a [String]) -> Tree<'a> {
        let nodes: Vec<(usize, &str)> = lines.iter().map(|line| (indent(line), line.trim_start_matches(' '))).collect();
        let mut names = vec![false; nodes.len()];
        let mut ids = HashMap::new();
        let mut columns: Option<usize> = None;
        for (i, &(depth, text)) in nodes.iter().enumerate() {
            if columns.is_some_and(|under| depth > under) {
                names[i] = true;
                continue;
            }
            columns = (text == "PROJECTION COLUMNS").then_some(depth);
            let kind = text.split(' ').next().unwrap_or_default();
            if let Some(id) = text[kind.len()..].strip_prefix(" id: ") {
                ids.entry(id.split(',').next().unwrap_or_default()).or_insert(i);
            }
        }
        Tree { nodes, ids, names, types }
    }

    fn kind(&self, i: usize) -> &'a str {
        self.nodes[i].1.split(' ').next().unwrap_or_default()
    }

    /// Past the last line under the node at `i`.
    fn end(&self, i: usize) -> usize {
        (i + 1..self.nodes.len()).find(|&j| self.nodes[j].0 <= self.nodes[i].0).unwrap_or(self.nodes.len())
    }

    /// The lines a level under the node at `i`.
    fn children(&self, i: usize) -> Vec<usize> {
        (i + 1..self.end(i)).filter(|&j| self.nodes[j].0 == self.nodes[i].0 + 2).collect()
    }

    /// The nodes under the node at `i` that are of its own query: those of a subquery inside it left out.
    fn own(&self, i: usize) -> Vec<usize> {
        let mut out = Vec::new();
        let mut j = i + 1;
        while j < self.end(i) {
            if matches!(self.kind(j), "QUERY" | "UNION") {
                j = self.end(j);
                continue;
            }
            if !self.names[j] {
                out.push(j);
            }
            j += 1;
        }
        out
    }

    fn section(&self, i: usize, name: &str) -> Option<usize> {
        self.children(i).into_iter().find(|&child| self.nodes[child].1 == name)
    }

    /// The nodes of the list that a section of the node at `i` holds.
    fn listed(&self, i: usize, name: &str) -> Option<Vec<usize>> {
        let list = self.children(self.section(i, name)?).into_iter().find(|&child| self.kind(child) == "LIST")?;
        Some(self.children(list))
    }

    /// Whether the node at `i` is a sort that fills in rows: `ORDER BY … WITH FILL`.
    fn filled(&self, i: usize) -> bool {
        self.kind(i) == "SORT" && fields(self.nodes[i].1).contains(&("with_fill", "1"))
    }

    /// The placeholder the node at `i` numbers, where it is the type's name of one of the
    /// engine's stand-ins: a text constant that ends in the engine's comment ([`mark`]).
    fn marker(&self, i: usize) -> Option<usize> {
        let (rest, ty) = self.nodes[i].1.strip_prefix("CONSTANT id: ")?.rsplit_once(", constant_value_type: ")?;
        let value = rest.split_once("constant_value: ")?.1;
        let k: usize = value.strip_suffix("*/'").filter(|_| ty == "String")?.rsplit_once(" /*reylo ")?.1.parse().ok()?;
        (k < self.types.len()).then_some(k)
    }

    /// What the server computed the node at `i` from, where it is a constant it folded: the node
    /// under its `EXPRESSION`. The node itself otherwise.
    fn unfolded(&self, i: usize) -> usize {
        match self.kind(i) {
            "CONSTANT" => self.section(i, "EXPRESSION").and_then(|expression| self.children(expression).first().copied()).unwrap_or(i),
            _ => i,
        }
    }

    /// The placeholder the node at `i` stands for, where it is one of the engine's stand-ins: a
    /// column, `materialize(defaultValueOfTypeName(…))`, or a constant, `CAST(…, …)`, whose
    /// type's name is marked, or a type's default, `defaultValueOfTypeName(…)`.
    fn stand_in(&self, i: usize) -> Option<usize> {
        let (name, _) = function(self.nodes[i].1)?;
        let arguments = self.listed(i, "ARGUMENTS")?;
        let last = self.unfolded(*arguments.last()?);
        match name {
            "CAST" | "_CAST" | "defaultValueOfTypeName" => self.marker(last),
            "materialize" if arguments.len() == 1 => self.stand_in(last).filter(|_| function(self.nodes[last].1).is_some_and(|(inner, _)| inner == "defaultValueOfTypeName")),
            _ => None,
        }
    }

    /// What the node at `i` is computed from, added to `operands`, where it is an operand or an
    /// arithmetic operator's result: a parameter's stand-in, a column or a constant, each by its
    /// type, and the operands of each of an operator's arguments.
    fn operands(&self, i: usize, operands: &mut Operands) -> Option<()> {
        let text = self.nodes[i].1;
        if let Some(k) = self.stand_in(i) {
            operands.parameters.push(self.types[k].clone());
            return Some(());
        }
        if let Some((_, ty, _)) = column(text) {
            operands.others.push(ty.to_string());
            return Some(());
        }
        if text.starts_with("CONSTANT id: ") {
            // A constant the server computed keeps what computed it under it: where that is
            // arithmetic, its operands are the value's, and the constant is one by its own type
            // otherwise.
            let folded = Some(self.unfolded(i)).filter(|&computed| computed != i).and_then(|computed| {
                let mut inner = Operands::default();
                self.operands(computed, &mut inner).map(|_| inner)
            });
            match folded {
                Some(inner) => {
                    operands.parameters.extend(inner.parameters);
                    operands.others.extend(inner.others);
                }
                None => operands.others.push(text.rsplit_once(", constant_value_type: ")?.1.to_string()),
            }
            return Some(());
        }
        let (name, _) = function(text)?;
        if !matches!(name, "plus" | "minus" | "multiply" | "divide" | "modulo" | "negate" | "intDiv" | "abs") {
            return None;
        }
        self.listed(i, "ARGUMENTS")?.into_iter().try_for_each(|argument| self.operands(argument, operands))
    }

    /// The results of the choice between values the node at `i` is, where it is one: an `if`'s
    /// two, a `multiIf`'s after each condition and its last, and a `CASE`'s after each value it
    /// compares with and its last.
    fn results(&self, i: usize) -> Option<Vec<usize>> {
        let (name, _) = function(self.nodes[i].1)?;
        let arguments = self.listed(i, "ARGUMENTS")?;
        let count = arguments.len();
        let places: Vec<usize> = match name {
            "if" if count == 3 => vec![1, 2],
            "multiIf" if count >= 3 && count % 2 == 1 => (1..count).step_by(2).chain([count - 1]).collect(),
            "caseWithExpression" if count >= 4 && count % 2 == 0 => (2..count - 1).step_by(2).chain([count - 1]).collect(),
            _ => return None,
        };
        Some(places.into_iter().map(|place| arguments[place]).collect())
    }

    /// The values the node at `i` may be, added to `picks`: each result of a choice, a text or a
    /// NULL the statement writes, or any value of the type its line says. `None` where its line
    /// says no type.
    fn picks(&self, i: usize, picks: &mut Vec<Pick>) -> Option<()> {
        if let Some(results) = self.results(i) {
            return results.into_iter().try_for_each(|result| self.picks(result, picks));
        }
        let text = self.nodes[i].1;
        // A constant with nothing under it is one the statement writes, and no computed one.
        let written = self.end(i) == i + 1;
        picks.push(if let Some(constant) = text.strip_prefix("CONSTANT id: ") {
            let (value, ty) = constant.split_once("constant_value: ")?.1.rsplit_once(", constant_value_type: ")?;
            match value.strip_prefix('\'').and_then(|value| value.strip_suffix('\'')) {
                Some(value) if written && ty == "String" && !value.contains(['\\', '\'']) => Pick::Text(value.to_string()),
                _ if written && value == "NULL" && ty == "Nullable(Nothing)" => Pick::Null,
                _ => Pick::Typed(ty.to_string()),
            }
        } else if let Some((_, ty, _)) = column(text) {
            Pick::Typed(ty.to_string())
        } else {
            Pick::Typed(text.strip_prefix("FUNCTION id: ")?.rsplit_once("result_type: ")?.1.to_string())
        });
        Some(())
    }

    /// What the lines from `from` to `to` compute depends on, added to `flow`: each parameter
    /// whose stand-in is among them, and those the values of each column among them depend on.
    fn collect(&self, from: usize, to: usize, seen: &mut HashSet<(usize, usize)>, flow: &mut Flow) {
        for i in (from..to).filter(|&i| !self.names[i]) {
            if let Some(k) = self.marker(i) {
                flow.of.push(self.types[k].clone());
            }
            if self.kind(i) == "COLUMN" {
                match column(self.nodes[i].1) {
                    Some((name, ty, source)) => self.sourced(source, name, ty, seen, flow),
                    None => flow.unknown = true,
                }
            }
        }
    }

    /// What the column `name` of the node with the id `source` depends on, added to `flow`. A
    /// source the engine does not know may be anything, so its columns may depend on a parameter.
    fn sourced(&self, source: &str, name: &str, ty: &str, seen: &mut HashSet<(usize, usize)>, flow: &mut Flow) {
        let Some(&at) = self.ids.get(source) else {
            flow.unknown = true;
            return;
        };
        match self.kind(at) {
            // A join's column holds the columns it joins under it, a lambda's argument, whose source
            // is the lambda or its list of arguments, is of what its function is given, and an
            // INTERPOLATE's column is the query's own: each is read where it stands.
            "JOIN" | "LAMBDA" | "ARGUMENTS" | "INTERPOLATE" => {}
            // A table's rows are its own, and a table function's are of its arguments, in a way
            // no type of theirs says.
            "TABLE" | "TABLE_FUNCTION" => {
                let mut given = Flow::default();
                self.collect(at + 1, self.end(at), seen, &mut given);
                flow.unknown |= given.depends();
            }
            // The expression the ARRAY JOIN unfolds into the column.
            "ARRAY_JOIN" => {
                let named: Vec<usize> = self.listed(at, "JOIN EXPRESSIONS").unwrap_or_default().into_iter().filter(|&c| column(self.nodes[c].1).is_some_and(|(joined, ..)| joined == name)).collect();
                flow.unknown |= named.is_empty();
                for c in named {
                    if seen.insert((at, c)) {
                        self.collect(c + 1, self.end(c), seen, flow);
                    }
                }
            }
            "QUERY" | "UNION" => {
                let columns = self.columns(at).unwrap_or_default();
                // The column by its name and its type, or by its name where a union's type is another.
                let own = format!("{name} {ty}");
                let mut places: Vec<usize> = (0..columns.len()).filter(|&c| columns[c] == own).collect();
                if places.is_empty() {
                    places = (0..columns.len()).filter(|&c| columns[c].strip_prefix(name).is_some_and(|rest| rest.starts_with(' '))).collect();
                }
                flow.unknown |= places.is_empty();
                for c in places {
                    self.produced(at, c, seen, flow);
                }
            }
            _ => flow.unknown = true,
        }
    }

    /// The columns of the query at `i`, each a name and a type, or of a set operation's first query.
    fn columns(&self, i: usize) -> Option<Vec<&'a str>> {
        match self.kind(i) {
            "QUERY" => Some(self.children(self.section(i, "PROJECTION COLUMNS")?).into_iter().map(|c| self.nodes[c].1).collect()),
            "UNION" => self.columns(*self.listed(i, "QUERIES")?.first()?),
            _ => None,
        }
    }

    /// Whether the column numbered `c` of the query at `i` is a conversion to a type the statement
    /// names: a `CAST` at the top of what it computes, or of what the server folded it from,
    /// whose type is a constant the statement writes, with nothing under it that it was computed
    /// from. A column read from a subquery is what the subquery's column is, and a set
    /// operation's what each of its queries' is.
    fn converted(&self, i: usize, c: usize, seen: &mut HashSet<(usize, usize)>) -> bool {
        match self.kind(i) {
            "QUERY" => {
                let Some(item) = self.listed(i, "PROJECTION").and_then(|items| items.get(c).copied()) else { return false };
                // What a constant was folded from stands under it.
                let top = self.unfolded(item);
                if function(self.nodes[top].1).is_some_and(|(name, _)| matches!(name, "CAST" | "_CAST")) {
                    // The type it converts to is its last argument.
                    let named = self.listed(top, "ARGUMENTS").and_then(|arguments| arguments.last().copied());
                    return named.is_some_and(|ty| self.kind(ty) == "CONSTANT" && self.end(ty) == ty + 1);
                }
                // A subquery's column, by its name and its type, each one it may be.
                let Some((name, ty, source)) = column(self.nodes[top].1) else { return false };
                let Some(&at) = self.ids.get(source) else { return false };
                let Some(columns) = self.columns(at) else { return false };
                let own = format!("{name} {ty}");
                let places: Vec<usize> = (0..columns.len()).filter(|&place| columns[place] == own).collect();
                seen.insert((i, c)) && !places.is_empty() && places.into_iter().all(|place| self.converted(at, place, seen))
            }
            "UNION" => self.listed(i, "QUERIES").is_some_and(|queries| !queries.is_empty() && queries.into_iter().all(|query| self.converted(query, c, seen))),
            _ => false,
        }
    }

    /// What the column numbered `c` of the query at `i` depends on, added to `flow`: in a set
    /// operation, the column of each of its queries.
    fn produced(&self, i: usize, c: usize, seen: &mut HashSet<(usize, usize)>, flow: &mut Flow) {
        match self.kind(i) {
            // A column read a second time has been added.
            "QUERY" if !seen.insert((i, c)) => {}
            "QUERY" => match self.listed(i, "PROJECTION").and_then(|items| items.get(c).copied()) {
                Some(item) => self.collect(item, self.end(item), seen, flow),
                None => flow.unknown = true,
            },
            "UNION" => match self.listed(i, "QUERIES") {
                Some(queries) => queries.into_iter().for_each(|query| self.produced(query, c, seen, flow)),
                None => flow.unknown = true,
            },
            _ => flow.unknown = true,
        }
    }
}

/// Which of a SELECT's columns hold values that depend on a parameter, from the server's tree of
/// the SELECT with each parameter written as one of the engine's stand-ins, whose placeholder's
/// type `types` gives by its number. The tree has each alias and each `WITH` written out where it
/// is used, each `*` as its columns, and each column of a subquery by the query it comes from, so
/// a column depends on a parameter where its expression holds one, or reads a column that does:
/// of a subquery, a set operation, an `ARRAY JOIN` or a table function. A row a `WITH FILL` adds
/// is of the parameters that bound it. A parameter that only keeps rows, in a `WHERE` or a join's
/// condition, is in no column. Every column may depend on one where the tree does not show the
/// stand-in of each placeholder in `written`, the ones the SELECT holds: the server folded it into
/// what it computed. `None` where the lines are no query's tree, and where an `INTERPOLATE`
/// computes with a parameter: it converts what it computes to its column's type, inside the SELECT.
pub fn flows(lines: &[&str], types: &[String], written: &[usize]) -> Option<Vec<Flow>> {
    let tree = Tree::read(lines, types)?;
    let count = tree.columns(0)?.len();
    let within = |from: usize, to: usize| {
        let mut flow = Flow::default();
        tree.collect(from, to, &mut HashSet::new(), &mut flow);
        flow
    };
    let nodes: Vec<usize> = (0..tree.nodes.len()).filter(|&i| !tree.names[i]).collect();
    if nodes.iter().any(|&i| tree.nodes[i].1 == "INTERPOLATE" && within(i + 1, tree.end(i)).depends()) {
        return None;
    }
    let mut flows: Vec<Flow> = (0..count)
        .map(|c| {
            let mut flow = Flow::default();
            tree.produced(0, c, &mut HashSet::new(), &mut flow);
            flow
        })
        .collect();
    let shown: HashSet<usize> = nodes.iter().filter_map(|&i| tree.marker(i)).collect();
    // A row a WITH FILL adds is of the parameters that bound it, whatever its columns compute.
    let filled = nodes.iter().any(|&i| tree.filled(i)) && !shown.is_empty();
    if filled || written.iter().any(|k| !shown.contains(k)) {
        flows.iter_mut().for_each(|flow| flow.unknown = true);
    }
    Some(flows)
}

/// What each of a SELECT's columns is computed from, where it is one operand or is computed from
/// several with arithmetic operators alone: a sum, a difference, a product, a quotient, a
/// remainder, a negation, an absolute value. `None` of a column anything else computes, and of
/// every column where the lines are no one query's tree.
pub fn operands(lines: &[&str], types: &[String]) -> Vec<Option<Operands>> {
    let Some(tree) = Tree::read(lines, types).filter(|tree| tree.kind(0) == "QUERY") else { return Vec::new() };
    let computed = |item: usize| {
        let mut operands = Operands::default();
        tree.operands(item, &mut operands).map(|_| operands)
    };
    tree.listed(0, "PROJECTION").unwrap_or_default().into_iter().map(computed).collect()
}

/// The values each of a SELECT's columns is one of, where the column is a choice between values:
/// an `if`, a `multiIf` or a `CASE`, whose results may be such choices themselves. `None` of any
/// other column, of every column where the lines are no one query's tree, and of every column of
/// a query that adds rows of its own after it computes its columns, whose values are no result of
/// the choice: the rows its own WITH FILL adds, and those of its totals, rollup, cube or grouping
/// sets. A query it reads from may add rows, each of which the choice is computed for.
pub fn choices(lines: &[&str]) -> Vec<Option<Vec<Pick>>> {
    let Some(tree) = Tree::read(lines, &[]).filter(|tree| tree.kind(0) == "QUERY") else { return Vec::new() };
    let root = fields(tree.nodes[0].1);
    let adds_rows = root.iter().any(|&(key, value)| (key, value) == ("is_group_by_with_totals", "1") || key == "group_by_type") || tree.listed(0, "ORDER BY").unwrap_or_default().into_iter().any(|sort| tree.filled(sort));
    if adds_rows {
        return vec![None; tree.columns(0).map_or(0, |columns| columns.len())];
    }
    let chosen = |item: usize| {
        tree.results(item)?;
        let mut picks = Vec::new();
        tree.picks(item, &mut picks).map(|_| picks)
    };
    tree.listed(0, "PROJECTION").unwrap_or_default().into_iter().map(chosen).collect()
}

/// Which of a SELECT's columns are each a conversion to a type the statement names, a `CAST` at
/// the top of what the column computes: the type such a column has is the statement's to say,
/// whatever value a parameter the server read as a constant has. `None` where the lines are no
/// query's tree.
pub fn conversions(lines: &[&str]) -> Option<Vec<bool>> {
    let tree = Tree::read(lines, &[])?;
    let count = tree.columns(0)?.len();
    Some((0..count).map(|c| tree.converted(0, c, &mut HashSet::new())).collect())
}

/// Whether a `SETTINGS` clause of the statement turns the setting `name` on, to any value but 0, as
/// its tree writes them, a subquery's included. The tree writes a text a setting is given as it
/// is, so a clause may seem to set a setting it does not: one that seems to turn it on only adds a
/// refusal, and none is read as turning it off. `None` where the lines are no query's tree, which
/// may set it either way.
pub fn setting(lines: &[&str], name: &str) -> Option<bool> {
    let tree = Tree::read(lines, &[])?;
    let set = |i: usize| tree.nodes[i].1.strip_prefix("SETTINGS ").into_iter().flat_map(pairs).any(|(key, value)| key == name && value != "0");
    Some((0..tree.nodes.len()).any(|i| !tree.names[i] && set(i)))
}

/// How many `SETTINGS` clauses the tree shows of the statement's own query, or of the queries of
/// its set operation, and not a subquery's. Where that clause sets `limit` or `offset`, the server
/// writes them as the query's own LIMIT and OFFSET and shows none of the clause, so this is held to
/// how many its parse has; a subquery's clause it keeps, and writes again at each place the
/// subquery is read. `None` where the lines are no query's tree.
pub fn clauses(lines: &[&str]) -> Option<usize> {
    let tree = Tree::read(lines, &[])?;
    let parent = |i: usize| (0..i).rev().find(|&j| tree.nodes[j].0 + 2 == tree.nodes[i].0);
    let top = |i: usize| {
        let mut at = parent(i);
        while let Some(j) = at {
            if !matches!(tree.kind(j), "QUERY" | "UNION" | "QUERIES" | "LIST") {
                return false;
            }
            at = parent(j);
        }
        true
    };
    Some((0..tree.nodes.len()).filter(|&i| !tree.names[i] && tree.kind(i) == "SETTINGS" && top(i)).count())
}

/// What each item of a SELECT's list is, from the server's tree of the statement as it parses it,
/// before it reads any name (`EXPLAIN QUERY TREE run_passes = 0`): that tree keeps each alias on
/// its node, right after the node's id, keeps a `*` a matcher, and has a column read as it is be
/// the name it is written as. Of a set operation, its first query's: its columns are named by
/// that query. `None` where the lines are no such tree.
pub fn items(lines: &[&str]) -> Option<Vec<Item>> {
    let tree = Tree::read(lines, &[])?;
    let mut query = 0;
    while tree.kind(query) == "UNION" {
        query = *tree.listed(query, "QUERIES")?.first()?;
    }
    if tree.kind(query) != "QUERY" {
        return None;
    }
    let item = |i: usize| {
        let text = tree.nodes[i].1;
        match tree.kind(i) {
            "MATCHER" => Item::Star,
            _ if function(text).is_some_and(|(name, _)| name == "untuple") => Item::Star,
            "IDENTIFIER" => Item::Named,
            _ if text.split_once(", ").is_some_and(|(_, rest)| rest.starts_with("alias: ")) => Item::Named,
            _ => Item::Unnamed,
        }
    };
    Some(tree.listed(query, "PROJECTION")?.into_iter().map(item).collect())
}

/// The lines of one of the engine's stand-ins of a column as the server's tree writes them,
/// `depth` spaces in, its nodes numbered from `id`: of the placeholder numbered `k`, of the type `ty`.
#[cfg(test)]
pub(crate) fn stand_in(depth: usize, id: usize, ty: &str, k: usize) -> String {
    let d = " ".repeat(depth);
    let name = ty.replace('\'', "\\'");
    format!("{d}FUNCTION id: {id}, function_name: materialize, function_type: ordinary, result_type: {ty}\n{d}  ARGUMENTS\n{d}    LIST id: {}, nodes: 1\n{d}      FUNCTION id: {}, function_name: defaultValueOfTypeName, function_type: ordinary, result_type: {ty}\n{d}        ARGUMENTS\n{d}          LIST id: {}, nodes: 1\n{d}            CONSTANT id: {}, constant_value: '{name}{}', constant_value_type: String", id + 1, id + 2, id + 3, id + 4, mark(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server's own trees, of ClickHouse 26.9, each of the statement named above it.
    const FLOWS: &[(&str, &str, &[&str], &[bool])] = &[
        // a subquery's column, read through a star: SELECT * FROM (SELECT 11 AS id, materialize(defaultValueOfTypeName('UInt64 /*reylo 0*/')) AS a)
        ("a subquery's column, read through a star", r#"QUERY id: 0
  PROJECTION COLUMNS
    id UInt8
    a UInt64
  PROJECTION
    LIST id: 1, nodes: 2
      COLUMN id: 2, column_name: id, result_type: UInt8, source_id: 3
      COLUMN id: 4, column_name: a, result_type: UInt64, source_id: 3
  JOIN TREE
    QUERY id: 3, alias: __table1, is_subquery: 1
      PROJECTION COLUMNS
        id UInt8
        a UInt64
      PROJECTION
        LIST id: 5, nodes: 2
          CONSTANT id: 6, constant_value: UInt64_11, constant_value_type: UInt8
          FUNCTION id: 7, function_name: materialize, function_type: ordinary, result_type: UInt64
            ARGUMENTS
              LIST id: 8, nodes: 1
                CONSTANT id: 9, constant_value: UInt64_0, constant_value_type: UInt64
                  EXPRESSION
                    FUNCTION id: 10, function_name: defaultValueOfTypeName, function_type: ordinary, result_type: UInt64
                      ARGUMENTS
                        LIST id: 11, nodes: 1
                          CONSTANT id: 12, constant_value: 'UInt64 /*reylo 0*/', constant_value_type: String
      JOIN TREE
        TABLE id: 13, alias: __table2, table_name: system.one"#, &["UInt64"], &[false, true]),
        // a WITH's name, and a name of what computes with it: WITH materialize(defaultValueOfTypeName('UInt64 /*reylo 0*/')) AS x SELECT 10, x, x + 1 AS y
        ("a WITH's name, and a name of what computes with it", r#"QUERY id: 0
  PROJECTION COLUMNS
    10 UInt8
    x UInt64
    y UInt64
  PROJECTION
    LIST id: 1, nodes: 3
      CONSTANT id: 2, constant_value: UInt64_10, constant_value_type: UInt8
      FUNCTION id: 3, function_name: materialize, function_type: ordinary, result_type: UInt64
        ARGUMENTS
          LIST id: 4, nodes: 1
            CONSTANT id: 5, constant_value: UInt64_0, constant_value_type: UInt64
              EXPRESSION
                FUNCTION id: 6, function_name: defaultValueOfTypeName, function_type: ordinary, result_type: UInt64
                  ARGUMENTS
                    LIST id: 7, nodes: 1
                      CONSTANT id: 8, constant_value: 'UInt64 /*reylo 0*/', constant_value_type: String
      FUNCTION id: 9, function_name: plus, function_type: ordinary, result_type: UInt64
        ARGUMENTS
          LIST id: 10, nodes: 2
            FUNCTION id: 3, function_name: materialize, function_type: ordinary, result_type: UInt64
              ARGUMENTS
                LIST id: 4, nodes: 1
                  CONSTANT id: 5, constant_value: UInt64_0, constant_value_type: UInt64
                    EXPRESSION
                      FUNCTION id: 6, function_name: defaultValueOfTypeName, function_type: ordinary, result_type: UInt64
                        ARGUMENTS
                          LIST id: 7, nodes: 1
                            CONSTANT id: 8, constant_value: 'UInt64 /*reylo 0*/', constant_value_type: String
            CONSTANT id: 11, constant_value: UInt64_1, constant_value_type: UInt8
  JOIN TREE
    TABLE id: 12, alias: __table1, table_name: _temporary_and_external_tables._tmp_967a4063-211d-4f17-84de-a4c490d71a34, temporary_table_name: table"#, &["UInt64"], &[false, true, true]),
        // a set operation's column, of any of its queries: SELECT id FROM src UNION ALL SELECT materialize(defaultValueOfTypeName('UInt64 /*reylo 0*/'))
        ("a set operation's column, of any of its queries", r#"UNION id: 0, union_mode: UNION_ALL
  QUERIES
    LIST id: 1, nodes: 2
      QUERY id: 2, alias: __table1
        PROJECTION COLUMNS
          id UInt8
        PROJECTION
          LIST id: 3, nodes: 1
            COLUMN id: 4, column_name: id, result_type: UInt8, source_id: 5
        JOIN TREE
          TABLE id: 5, alias: __table2, table_name: default.src
      QUERY id: 6, alias: __table3
        PROJECTION COLUMNS
          materialize(defaultValueOfTypeName('UInt64 /*reylo 0*/')) UInt64
        PROJECTION
          LIST id: 7, nodes: 1
            FUNCTION id: 8, function_name: materialize, function_type: ordinary, result_type: UInt64
              ARGUMENTS
                LIST id: 9, nodes: 1
                  CONSTANT id: 10, constant_value: UInt64_0, constant_value_type: UInt64
                    EXPRESSION
                      FUNCTION id: 11, function_name: defaultValueOfTypeName, function_type: ordinary, result_type: UInt64
                        ARGUMENTS
                          LIST id: 12, nodes: 1
                            CONSTANT id: 13, constant_value: 'UInt64 /*reylo 0*/', constant_value_type: String
        JOIN TREE
          TABLE id: 14, alias: __table4, table_name: _temporary_and_external_tables._tmp_378e95f3-7892-4b99-a3e5-d52e5c42eed5, temporary_table_name: table"#, &["UInt64"], &[true]),
        // a common table expression's column: WITH c AS (SELECT id, materialize(defaultValueOfTypeName('UInt64 /*reylo 0*/')) + 1 AS v FROM src) SELECT c.id, v FROM c
        ("a common table expression's column", r#"QUERY id: 0
  PROJECTION COLUMNS
    id UInt8
    v UInt64
  PROJECTION
    LIST id: 1, nodes: 2
      COLUMN id: 2, column_name: id, result_type: UInt8, source_id: 3
      COLUMN id: 4, column_name: v, result_type: UInt64, source_id: 3
  JOIN TREE
    QUERY id: 3, alias: __table1, is_subquery: 1, is_cte: 1, cte_name: c
      PROJECTION COLUMNS
        id UInt8
        v UInt64
      PROJECTION
        LIST id: 5, nodes: 2
          COLUMN id: 6, column_name: id, result_type: UInt8, source_id: 7
          FUNCTION id: 8, function_name: plus, function_type: ordinary, result_type: UInt64
            ARGUMENTS
              LIST id: 9, nodes: 2
                FUNCTION id: 10, function_name: materialize, function_type: ordinary, result_type: UInt64
                  ARGUMENTS
                    LIST id: 11, nodes: 1
                      CONSTANT id: 12, constant_value: UInt64_0, constant_value_type: UInt64
                        EXPRESSION
                          FUNCTION id: 13, function_name: defaultValueOfTypeName, function_type: ordinary, result_type: UInt64
                            ARGUMENTS
                              LIST id: 14, nodes: 1
                                CONSTANT id: 15, constant_value: 'UInt64 /*reylo 0*/', constant_value_type: String
                CONSTANT id: 16, constant_value: UInt64_1, constant_value_type: UInt8
      JOIN TREE
        TABLE id: 7, alias: __table2, table_name: default.src"#, &["UInt64"], &[false, true]),
        // an ARRAY JOIN's column, and no column of a join or of a condition: SELECT id, e, y FROM src ARRAY JOIN [materialize(defaultValueOfTypeName('UInt64 /*reylo 0*/'))] AS e JOIN o USING (id) WHERE id IN (SELECT materialize(defaultValueOfTypeName('UInt64 /*reylo 1*/')))
        ("an ARRAY JOIN's column, and no column of a join or of a condition", r#"QUERY id: 0
  PROJECTION COLUMNS
    id UInt8
    e UInt64
    y UInt64
  PROJECTION
    LIST id: 1, nodes: 3
      COLUMN id: 2, column_name: id, result_type: UInt8, source_id: 3
      COLUMN id: 4, column_name: __array_join_exp_1, result_type: UInt64, source_id: 5
      COLUMN id: 6, column_name: y, result_type: UInt64, source_id: 7
  JOIN TREE
    JOIN id: 8, strictness: ALL, kind: INNER
      LEFT TABLE EXPRESSION
        ARRAY_JOIN id: 5, is_left: 0
          TABLE EXPRESSION
            TABLE id: 3, alias: __table2, table_name: default.src
          JOIN EXPRESSIONS
            LIST id: 9, nodes: 1
              COLUMN id: 10, alias: __array_join_exp_1, column_name: __array_join_exp_1, result_type: UInt64, source_id: 5
                EXPRESSION
                  FUNCTION id: 11, function_name: array, function_type: ordinary, result_type: Array(UInt64)
                    ARGUMENTS
                      LIST id: 12, nodes: 1
                        FUNCTION id: 13, function_name: materialize, function_type: ordinary, result_type: UInt64
                          ARGUMENTS
                            LIST id: 14, nodes: 1
                              CONSTANT id: 15, constant_value: UInt64_0, constant_value_type: UInt64
                                EXPRESSION
                                  FUNCTION id: 16, function_name: defaultValueOfTypeName, function_type: ordinary, result_type: UInt64
                                    ARGUMENTS
                                      LIST id: 17, nodes: 1
                                        CONSTANT id: 18, constant_value: 'UInt64 /*reylo 0*/', constant_value_type: String
      RIGHT TABLE EXPRESSION
        TABLE id: 7, alias: __table3, table_name: default.o
      JOIN EXPRESSION
        LIST id: 19, nodes: 1
          COLUMN id: 20, column_name: id, result_type: UInt8, source_id: 8
            EXPRESSION
              LIST id: 21, nodes: 2
                COLUMN id: 22, column_name: id, result_type: UInt8, source_id: 3
                COLUMN id: 23, column_name: id, result_type: UInt8, source_id: 7
  WHERE
    FUNCTION id: 24, function_name: in, function_type: ordinary, result_type: UInt8
      ARGUMENTS
        LIST id: 25, nodes: 2
          COLUMN id: 2, column_name: id, result_type: UInt8, source_id: 3
          QUERY id: 26, is_subquery: 1
            PROJECTION COLUMNS
              materialize(defaultValueOfTypeName('UInt64 /*reylo 1*/')) UInt64
            PROJECTION
              LIST id: 27, nodes: 1
                FUNCTION id: 28, function_name: materialize, function_type: ordinary, result_type: UInt64
                  ARGUMENTS
                    LIST id: 29, nodes: 1
                      CONSTANT id: 30, constant_value: UInt64_0, constant_value_type: UInt64
                        EXPRESSION
                          FUNCTION id: 31, function_name: defaultValueOfTypeName, function_type: ordinary, result_type: UInt64
                            ARGUMENTS
                              LIST id: 32, nodes: 1
                                CONSTANT id: 33, constant_value: 'UInt64 /*reylo 1*/', constant_value_type: String
            JOIN TREE
              TABLE id: 34, alias: __table1, table_name: system.one"#, &["UInt64", "UInt64"], &[false, true, false]),
        // a parameter that only keeps rows is in no column: SELECT id, x FROM src WHERE x = materialize(defaultValueOfTypeName('UInt64 /*reylo 0*/')) ORDER BY id LIMIT 3
        ("a parameter that only keeps rows is in no column", r#"QUERY id: 0
  PROJECTION COLUMNS
    id UInt8
    x UInt64
  PROJECTION
    LIST id: 1, nodes: 2
      COLUMN id: 2, column_name: id, result_type: UInt8, source_id: 3
      COLUMN id: 4, column_name: x, result_type: UInt64, source_id: 3
  JOIN TREE
    TABLE id: 3, alias: __table1, table_name: default.src
  WHERE
    FUNCTION id: 5, function_name: equals, function_type: ordinary, result_type: UInt8
      ARGUMENTS
        LIST id: 6, nodes: 2
          COLUMN id: 4, column_name: x, result_type: UInt64, source_id: 3
          FUNCTION id: 7, function_name: materialize, function_type: ordinary, result_type: UInt64
            ARGUMENTS
              LIST id: 8, nodes: 1
                CONSTANT id: 9, constant_value: UInt64_0, constant_value_type: UInt64
                  EXPRESSION
                    FUNCTION id: 10, function_name: defaultValueOfTypeName, function_type: ordinary, result_type: UInt64
                      ARGUMENTS
                        LIST id: 11, nodes: 1
                          CONSTANT id: 12, constant_value: 'UInt64 /*reylo 0*/', constant_value_type: String
  ORDER BY
    LIST id: 13, nodes: 1
      SORT id: 14, sort_direction: ASCENDING, with_fill: 0
        EXPRESSION id
          COLUMN id: 2, column_name: id, result_type: UInt8, source_id: 3
  LIMIT
    CONSTANT id: 15, constant_value: UInt64_3, constant_value_type: UInt64"#, &["UInt64"], &[false, false]),
        // a scalar subquery that holds one: SELECT 1, (SELECT max(x) FROM src WHERE x = materialize(defaultValueOfTypeName('UInt64 /*reylo 0*/')))
        ("a scalar subquery that holds one", r#"QUERY id: 0
  PROJECTION COLUMNS
    1 UInt8
    _subquery_1 Nullable(UInt64)
  PROJECTION
    LIST id: 1, nodes: 2
      CONSTANT id: 2, constant_value: UInt64_1, constant_value_type: UInt8
      CONSTANT id: 3, constant_value: UInt64_0, constant_value_type: Nullable(UInt64)
        EXPRESSION
          QUERY id: 4, is_subquery: 1
            PROJECTION COLUMNS
              max(x) UInt64
            PROJECTION
              LIST id: 5, nodes: 1
                FUNCTION id: 6, function_name: max, function_type: aggregate, result_type: UInt64
                  ARGUMENTS
                    LIST id: 7, nodes: 1
                      COLUMN id: 8, column_name: x, result_type: UInt64, source_id: 9
            JOIN TREE
              TABLE id: 9, table_name: default.src
            WHERE
              FUNCTION id: 10, function_name: equals, function_type: ordinary, result_type: UInt8
                ARGUMENTS
                  LIST id: 11, nodes: 2
                    COLUMN id: 8, column_name: x, result_type: UInt64, source_id: 9
                    FUNCTION id: 12, function_name: materialize, function_type: ordinary, result_type: UInt64
                      ARGUMENTS
                        LIST id: 13, nodes: 1
                          CONSTANT id: 14, constant_value: UInt64_0, constant_value_type: UInt64
                            EXPRESSION
                              FUNCTION id: 15, function_name: defaultValueOfTypeName, function_type: ordinary, result_type: UInt64
                                ARGUMENTS
                                  LIST id: 16, nodes: 1
                                    CONSTANT id: 17, constant_value: 'UInt64 /*reylo 0*/', constant_value_type: String
  JOIN TREE
    TABLE id: 18, alias: __table1, table_name: _temporary_and_external_tables._tmp_0e6405ef-e816-460c-a677-0896b5f63c68, temporary_table_name: table"#, &["UInt64"], &[false, true]),
        // a constant of a parameter's type, and not the statement's own conversion: SELECT x IN (CAST(1, 'UInt64 /*reylo 0*/'), 2), x, CAST(x, 'UInt64'), position('abc' IN CAST('a', 'String /*reylo 1*/')) FROM src WHERE id = CAST(1, 'UInt8') LIMIT CAST(1, 'UInt64 /*reylo 2*/')
        ("a constant of a parameter's type, and not the statement's own conversion", r#"QUERY id: 0
  PROJECTION COLUMNS
    in(x, (CAST(1, 'UInt64 /*reylo 0*/'), 2)) UInt8
    x UInt64
    CAST(x, 'UInt64') UInt64
    position(CAST('a', 'String /*reylo 1*/'), 'abc') UInt64
  PROJECTION
    LIST id: 1, nodes: 4
      FUNCTION id: 2, function_name: in, function_type: ordinary, result_type: UInt8
        ARGUMENTS
          LIST id: 3, nodes: 2
            COLUMN id: 4, column_name: x, result_type: UInt64, source_id: 5
            CONSTANT id: 6, constant_value: Tuple_(UInt64_1, UInt64_2), constant_value_type: Tuple(UInt64, UInt8)
              EXPRESSION
                FUNCTION id: 7, function_name: tuple, function_type: ordinary, result_type: Tuple(UInt64, UInt8)
                  ARGUMENTS
                    LIST id: 8, nodes: 2
                      CONSTANT id: 9, constant_value: UInt64_1, constant_value_type: UInt64
                        EXPRESSION
                          FUNCTION id: 10, function_name: CAST, function_type: ordinary, result_type: UInt64
                            ARGUMENTS
                              LIST id: 11, nodes: 2
                                CONSTANT id: 12, constant_value: UInt64_1, constant_value_type: UInt8
                                CONSTANT id: 13, constant_value: 'UInt64 /*reylo 0*/', constant_value_type: String
                      CONSTANT id: 14, constant_value: UInt64_2, constant_value_type: UInt8
      COLUMN id: 4, column_name: x, result_type: UInt64, source_id: 5
      FUNCTION id: 15, function_name: CAST, function_type: ordinary, result_type: UInt64
        ARGUMENTS
          LIST id: 16, nodes: 2
            COLUMN id: 4, column_name: x, result_type: UInt64, source_id: 5
            CONSTANT id: 17, constant_value: 'UInt64', constant_value_type: String
      CONSTANT id: 18, constant_value: UInt64_0, constant_value_type: UInt64
        EXPRESSION
          FUNCTION id: 19, function_name: position, function_type: ordinary, result_type: UInt64
            ARGUMENTS
              LIST id: 20, nodes: 2
                CONSTANT id: 21, constant_value: 'a', constant_value_type: String
                  EXPRESSION
                    FUNCTION id: 22, function_name: CAST, function_type: ordinary, result_type: String
                      ARGUMENTS
                        LIST id: 23, nodes: 2
                          CONSTANT id: 24, constant_value: 'a', constant_value_type: String
                          CONSTANT id: 25, constant_value: 'String /*reylo 1*/', constant_value_type: String
                CONSTANT id: 26, constant_value: 'abc', constant_value_type: String
  JOIN TREE
    TABLE id: 5, alias: __table1, table_name: default.src
  WHERE
    FUNCTION id: 27, function_name: equals, function_type: ordinary, result_type: UInt8
      ARGUMENTS
        LIST id: 28, nodes: 2
          COLUMN id: 29, column_name: id, result_type: UInt8, source_id: 5
          CONSTANT id: 30, constant_value: UInt64_1, constant_value_type: UInt8
            EXPRESSION
              FUNCTION id: 31, function_name: CAST, function_type: ordinary, result_type: UInt8
                ARGUMENTS
                  LIST id: 32, nodes: 2
                    CONSTANT id: 33, constant_value: UInt64_1, constant_value_type: UInt8
                    CONSTANT id: 34, constant_value: 'UInt8', constant_value_type: String
  LIMIT
    CONSTANT id: 35, constant_value: UInt64_1, constant_value_type: UInt64
      EXPRESSION
        FUNCTION id: 36, function_name: CAST, function_type: ordinary, result_type: UInt64
          ARGUMENTS
            LIST id: 37, nodes: 2
              CONSTANT id: 38, constant_value: UInt64_1, constant_value_type: UInt8
              CONSTANT id: 39, constant_value: 'UInt64 /*reylo 2*/', constant_value_type: String"#, &["UInt64", "String", "UInt64"], &[true, false, false, true]),
        // a table function's rows are of its arguments: SELECT number, 1 FROM numbers(CAST(3, 'UInt64 /*reylo 0*/'))
        ("a table function's rows are of its arguments", r#"QUERY id: 0
  PROJECTION COLUMNS
    number UInt64
    1 UInt8
  PROJECTION
    LIST id: 1, nodes: 2
      COLUMN id: 2, column_name: number, result_type: UInt64, source_id: 3
      CONSTANT id: 4, constant_value: UInt64_1, constant_value_type: UInt8
  JOIN TREE
    TABLE_FUNCTION id: 3, alias: __table1, table_function_name: numbers
      ARGUMENTS
        LIST id: 5, nodes: 1
          CONSTANT id: 6, constant_value: UInt64_3, constant_value_type: UInt64
            EXPRESSION
              FUNCTION id: 7, function_name: CAST, function_type: ordinary, result_type: UInt64
                ARGUMENTS
                  LIST id: 8, nodes: 2
                    CONSTANT id: 9, constant_value: UInt64_3, constant_value_type: UInt8
                    CONSTANT id: 10, constant_value: 'UInt64 /*reylo 0*/', constant_value_type: String"#, &["UInt64"], &[true, false]),
        // a row a WITH FILL adds is of what bounds it: SELECT id, 1 FROM src ORDER BY id WITH FILL TO CAST(9, 'UInt8 /*reylo 0*/')
        ("a row a WITH FILL adds is of what bounds it", r#"QUERY id: 0
  PROJECTION COLUMNS
    id UInt8
    1 UInt8
  PROJECTION
    LIST id: 1, nodes: 2
      COLUMN id: 2, column_name: id, result_type: UInt8, source_id: 3
      CONSTANT id: 4, constant_value: UInt64_1, constant_value_type: UInt8
  JOIN TREE
    TABLE id: 3, alias: __table1, table_name: default.src
  ORDER BY
    LIST id: 5, nodes: 1
      SORT id: 6, sort_direction: ASCENDING, with_fill: 1
        EXPRESSION id
          COLUMN id: 2, column_name: id, result_type: UInt8, source_id: 3
        FILL TO
          CONSTANT id: 7, constant_value: UInt64_9, constant_value_type: UInt8
            EXPRESSION
              FUNCTION id: 8, function_name: CAST, function_type: ordinary, result_type: UInt8
                ARGUMENTS
                  LIST id: 9, nodes: 2
                    CONSTANT id: 10, constant_value: UInt64_9, constant_value_type: UInt8
                    CONSTANT id: 11, constant_value: 'UInt8 /*reylo 0*/', constant_value_type: String"#, &["UInt8"], &[true, true]),
    ];

    #[test]
    fn a_column_is_a_conversion_where_a_cast_stands_at_its_top() {
        let read = |tree: &str| conversions(&tree.lines().collect::<Vec<_>>());
        let query = |items: &str, count: usize| format!("QUERY id: 0\n  PROJECTION COLUMNS{}\n  PROJECTION\n    LIST id: 1, nodes: {count}\n{items}\n  JOIN TREE\n    TABLE id: 3, table_name: app.t", (0..count).map(|i| format!("\n    c{i} UInt8")).collect::<String>());
        // A CAST, one the server folded a constant from, and what is neither: a function that computes, and a table's column.
        let to = |depth: usize, id: usize| format!("\n{0}ARGUMENTS\n{0}  LIST id: {id}, nodes: 2\n{0}    COLUMN id: {1}, column_name: c4, result_type: UInt64, source_id: 3\n{0}    CONSTANT id: {2}, constant_value: 'UInt8', constant_value_type: String", " ".repeat(depth), id + 1, id + 2);
        let items = format!(
            "      FUNCTION id: 4, function_name: _CAST, function_type: ordinary, result_type: UInt8{}\n      CONSTANT id: 5, constant_value: UInt64_1, constant_value_type: UInt8\n        EXPRESSION\n          FUNCTION id: 6, function_name: CAST, function_type: ordinary, result_type: UInt8{}\n      FUNCTION id: 7, function_name: tupleElement, function_type: ordinary, result_type: UInt8\n      CONSTANT id: 8, constant_value: UInt64_1, constant_value_type: UInt8\n        EXPRESSION\n          FUNCTION id: 9, function_name: tupleElement, function_type: ordinary, result_type: UInt8\n      COLUMN id: 10, column_name: c4, result_type: UInt8, source_id: 3",
            to(8, 20),
            to(12, 30)
        );
        let items = items.as_str();
        assert_eq!(read(&query(items, 5)), Some(vec![true, true, false, false, false]));
        // A CAST to a type the statement computes names no one type: the constant it converts to was folded from something.
        let computed = query(items, 5).replacen("constant_value: 'UInt8', constant_value_type: String", "constant_value: 'UInt8', constant_value_type: String\n              EXPRESSION\n                FUNCTION id: 40, function_name: if, function_type: ordinary, result_type: String", 1);
        assert_eq!(read(&computed), Some(vec![false, true, false, false, false]));
        // A subquery's column is what the subquery's is, and a set operation's what each of its queries' is.
        let (_, starred, ..) = FLOWS[0];
        assert_eq!(read(starred), Some(vec![false, false]));
        let cast = |depth: usize| format!("{0}ARGUMENTS\n{0}  LIST id: 50, nodes: 2\n{0}    CONSTANT id: 51, constant_value: UInt64_1, constant_value_type: UInt8\n{0}    CONSTANT id: 52, constant_value: 'UInt8', constant_value_type: String", " ".repeat(depth));
        let through = format!("QUERY id: 0\n  PROJECTION COLUMNS\n    v UInt8\n  PROJECTION\n    LIST id: 1, nodes: 1\n      COLUMN id: 2, column_name: v, result_type: UInt8, source_id: 3\n  JOIN TREE\n    QUERY id: 3, is_subquery: 1\n      PROJECTION COLUMNS\n        v UInt8\n      PROJECTION\n        LIST id: 4, nodes: 1\n          FUNCTION id: 5, function_name: CAST, function_type: ordinary, result_type: UInt8\n{}", cast(12));
        let through = through.as_str();
        assert_eq!(read(through), Some(vec![true]));
        let union = format!("UNION id: 0, union_mode: UNION_ALL\n  QUERIES\n    LIST id: 1, nodes: 2\n      QUERY id: 2\n        PROJECTION COLUMNS\n          v UInt8\n        PROJECTION\n          LIST id: 3, nodes: 1\n            FUNCTION id: 4, function_name: CAST, function_type: ordinary, result_type: UInt8\n{0}\n      QUERY id: 5\n        PROJECTION COLUMNS\n          v UInt8\n        PROJECTION\n          LIST id: 6, nodes: 1\n            FUNCTION id: 7, function_name: plus, function_type: ordinary, result_type: UInt8\n{0}", cast(14));
        assert_eq!(read(&union), Some(vec![false]));
        assert_eq!(read(&union.replace("function_name: plus", "function_name: _CAST")), Some(vec![true]));
        assert_eq!(read("Expression"), None);
    }

    /// The types of a statement's placeholders, by their numbers.
    fn typed(types: &[&str]) -> Vec<String> {
        types.iter().map(|ty| ty.to_string()).collect()
    }

    /// Whether each column depends on a parameter, of a SELECT that holds each placeholder of `types`.
    fn depends(lines: &[&str], types: &[&str]) -> Option<Vec<bool>> {
        flows(lines, &typed(types), &(0..types.len()).collect::<Vec<_>>()).map(|flows| flows.iter().map(Flow::depends).collect())
    }

    #[test]
    fn a_column_s_parameters_are_told_by_the_stand_ins_the_engine_numbered() {
        let read = |tree: &str, types: &[&str]| flows(&tree.lines().collect::<Vec<_>>(), &typed(types), &(0..types.len()).collect::<Vec<_>>()).unwrap();
        let flow = |of: &[&str], unknown: bool| Flow { of: of.iter().map(|ty| ty.to_string()).collect(), unknown };
        // Each stand-in a column's values come from, by its placeholder's type, through a subquery and a name.
        let (_, starred, ..) = FLOWS[0];
        assert_eq!(read(starred, &["UInt64"]), [flow(&[], false), flow(&["UInt64"], false)]);
        let (_, named, ..) = FLOWS[1];
        assert_eq!(read(named, &["UInt64"])[2], flow(&["UInt64"], false));
        // A table function's rows are of its arguments in a way no type says, and so is a row a WITH FILL adds.
        let (_, numbers, ..) = FLOWS[8];
        assert_eq!(read(numbers, &["UInt64"]), [flow(&[], true), flow(&[], false)]);
        let (_, filled, ..) = FLOWS[9];
        assert!(read(filled, &["UInt8"]).iter().all(|flow| flow.unknown));
        // A stand-in the tree does not show was folded into what the server computed: any column may hold it.
        let (_, kept, ..) = FLOWS[5];
        let lines: Vec<&str> = kept.lines().collect();
        assert_eq!(flows(&lines, &typed(&["UInt64", "UInt8"]), &[0]).unwrap(), [flow(&[], false), flow(&[], false)]);
        assert!(flows(&lines, &typed(&["UInt64", "UInt8"]), &[0, 1]).unwrap().iter().all(|flow| flow.unknown));
        // A user's own materialize and CAST are no stand-ins, and neither is a marker past the placeholders.
        let own = starred.replace("'UInt64 /*reylo 0*/'", "'UInt64'");
        assert_eq!(flows(&own.lines().collect::<Vec<_>>(), &typed(&["UInt64"]), &[]).unwrap(), [flow(&[], false), flow(&[], false)]);
        assert_eq!(read(starred, &[]), [flow(&[], false), flow(&[], false)]);
    }

    #[test]
    fn a_column_is_a_choice_of_values_where_an_if_or_a_case_gives_it() {
        let query = |item: &str| format!("QUERY id: 0\n  PROJECTION COLUMNS\n    c0 String\n  PROJECTION\n    LIST id: 1, nodes: 1\n{item}\n  JOIN TREE\n    TABLE id: 3, table_name: app.t");
        let read = |item: &str| choices(&query(item).lines().collect::<Vec<_>>());
        // A node of a function's arguments, as far in as `depth` functions are.
        let node = |depth: usize, text: &str| format!("{:1$}{text}", "", 6 + 6 * depth);
        let text = |id: usize, value: &str| node(1, &format!("CONSTANT id: {id}, constant_value: '{value}', constant_value_type: String"));
        let condition = |id: usize| node(1, &format!("FUNCTION id: {id}, function_name: materialize, function_type: ordinary, result_type: Bool"));
        let chosen = |name: &str, arguments: &[String]| format!("      FUNCTION id: 2, function_name: {name}, function_type: ordinary, result_type: String\n        ARGUMENTS\n          LIST id: 4, nodes: {}\n{}", arguments.len(), arguments.join("\n"));
        let texts = |values: &[&str]| Some(values.iter().map(|value| Pick::Text(value.to_string())).collect::<Vec<_>>());
        assert_eq!(read(&chosen("if", &[condition(5), text(6, "paid"), text(7, "new")])), [texts(&["paid", "new"])]);
        assert_eq!(read(&chosen("multiIf", &[condition(5), text(6, "a"), condition(8), text(7, "b"), text(9, "c")])), [texts(&["a", "b", "c"])]);
        // A CASE that compares a value gives the result after each value it compares with, and its last.
        let compared = node(1, "CONSTANT id: 10, constant_value: UInt64_1, constant_value_type: UInt8");
        assert_eq!(read(&chosen("caseWithExpression", &[condition(5), compared.clone(), text(6, "a"), compared.replace("id: 10", "id: 11"), text(7, "b"), text(9, "c")])), [texts(&["a", "b", "c"])]);
        // A result may be a choice itself, a NULL, or any value of a type: a column's, a function's, a constant's that is computed or holds an escape.
        let inner = format!("{}\n{}\n{}\n{}\n{}\n{}", node(1, "FUNCTION id: 20, function_name: if, function_type: ordinary, result_type: Nullable(String)"), node(1, "  ARGUMENTS"), node(1, "    LIST id: 21, nodes: 3"), condition(22).replacen("", "      ", 1), text(23, "late").replacen("", "      ", 1), node(2, "CONSTANT id: 24, constant_value: NULL, constant_value_type: Nullable(Nothing)"));
        let column = node(1, "COLUMN id: 30, column_name: status, result_type: Enum8('new' = 1), source_id: 3");
        assert_eq!(read(&chosen("multiIf", &[condition(5), inner, condition(8), column, text(9, "it\\\\'s")])), [Some(vec![Pick::Text("late".into()), Pick::Null, Pick::Typed("Enum8('new' = 1)".into()), Pick::Typed("String".into())])]);
        let lowered = node(1, "FUNCTION id: 40, function_name: lower, function_type: ordinary, result_type: String");
        assert_eq!(read(&chosen("if", &[condition(5), text(6, "paid"), lowered])), [Some(vec![Pick::Text("paid".into()), Pick::Typed("String".into())])]);
        // Another function is no choice, and neither is what is no query's tree.
        assert_eq!(read(&chosen("concat", &[text(6, "paid"), text(7, "new")])), [None]);
        assert!(choices(&["Expression"]).is_empty());
        // A query that adds rows of its own gives values that are no result of the choice: a filled row's is the empty text.
        let labels = chosen("if", &[condition(5), text(6, "paid"), text(7, "new")]);
        for (from, to) in [("QUERY id: 0\n", "QUERY id: 0, is_group_by_with_totals: 1\n"), ("QUERY id: 0\n", "QUERY id: 0, group_by_type: rollup\n"), ("  JOIN TREE", "  ORDER BY\n    LIST id: 50, nodes: 1\n      SORT id: 51, sort_direction: ASCENDING, with_fill: 1\n        EXPRESSION\n          COLUMN id: 52, column_name: number, result_type: UInt64, source_id: 3\n  JOIN TREE")] {
            assert_eq!(choices(&query(&labels).replacen(from, to, 1).lines().collect::<Vec<_>>()), [None], "{to}");
        }
        // A query it reads from may add rows: the choice is computed for each of them.
        let source = "  JOIN TREE\n    QUERY id: 3, alias: __table1, is_subquery: 1\n      PROJECTION COLUMNS\n        number UInt64\n      PROJECTION\n        LIST id: 60, nodes: 1\n          COLUMN id: 61, column_name: number, result_type: UInt64, source_id: 62\n      JOIN TREE\n        TABLE id: 62, table_name: app.t\n      ORDER BY\n        LIST id: 63, nodes: 1\n          SORT id: 64, sort_direction: ASCENDING, with_fill: 1\n            EXPRESSION\n              COLUMN id: 61, column_name: number, result_type: UInt64, source_id: 62";
        assert_eq!(choices(&query(&labels).replacen("  JOIN TREE\n    TABLE id: 3, table_name: app.t", source, 1).lines().collect::<Vec<_>>()), [texts(&["paid", "new"])]);
    }

    #[test]
    fn a_column_s_operands_are_what_arithmetic_alone_computes_it_from() {
        let query = |ty: &str, item: &str| format!("QUERY id: 0\n  PROJECTION COLUMNS\n    c0 {ty}\n  PROJECTION\n    LIST id: 1, nodes: 1\n{item}\n  JOIN TREE\n    TABLE id: 3, table_name: app.t");
        let types = typed(&["UInt8", "UInt64"]);
        let read = |ty: &str, item: &str| operands(&query(ty, item).lines().collect::<Vec<_>>(), &types);
        let of = |parameters: &[&str], others: &[&str]| Some(Operands { parameters: parameters.iter().map(|ty| ty.to_string()).collect(), others: others.iter().map(|ty| ty.to_string()).collect() });
        // A parameter, a column and a constant are each an operand, by its type.
        let column = "COLUMN id: 11, column_name: n, result_type: UInt32, source_id: 3";
        let constant = "CONSTANT id: 12, constant_value: UInt64_3, constant_value_type: UInt8";
        assert_eq!(read("UInt8", &stand_in(6, 10, "UInt8", 0)), [of(&["UInt8"], &[])]);
        assert_eq!(read("UInt32", &format!("      {column}")), [of(&[], &["UInt32"])]);
        // A user's own materialize is no parameter.
        assert_eq!(read("UInt8", &stand_in(6, 10, "UInt8", 0).replace(" /*reylo 0*/", "")), [None]);
        // An operator's operands are those of its arguments, an operator's among them included.
        let operator = |name: &str, arguments: &[String]| format!("      FUNCTION id: 2, function_name: {name}, function_type: ordinary, result_type: UInt64\n        ARGUMENTS\n          LIST id: 4, nodes: {}\n{}", arguments.len(), arguments.join("\n"));
        let inner = format!("            FUNCTION id: 20, function_name: multiply, function_type: ordinary, result_type: UInt16\n              ARGUMENTS\n                LIST id: 21, nodes: 2\n{}\n                  {constant}", stand_in(18, 60, "UInt8", 0));
        assert_eq!(read("UInt64", &operator("plus", &[format!("            {column}"), inner.clone()])), [of(&["UInt8"], &["UInt32", "UInt8"])]);
        // A parameter written as a constant is its conversion to its type, the type's name marked.
        let converted = "            FUNCTION id: 30, function_name: CAST, function_type: ordinary, result_type: UInt64\n              ARGUMENTS\n                LIST id: 31, nodes: 2\n                  CONSTANT id: 32, constant_value: UInt64_1, constant_value_type: UInt8\n                  CONSTANT id: 33, constant_value: 'UInt64 /*reylo 1*/', constant_value_type: String";
        assert_eq!(read("UInt64", &operator("minus", &[format!("            {column}"), converted.to_string()])), [of(&["UInt64"], &["UInt32"])]);
        // Any other function computes what is no arithmetic on its arguments: a choice, a hash, a conversion.
        for name in ["if", "cityHash64", "toUInt64", "length"] {
            assert_eq!(read("UInt64", &operator(name, &[format!("            {column}"), inner.clone()])), [None], "{name}");
        }
        assert_eq!(read("UInt64", &operator("plus", &[format!("            {column}"), converted.replace("CAST", "toUInt64")])), [None]);
        // A constant the server computed with arithmetic stands for what it was computed from, and any other is an operand by its own type.
        let folded = |name: &str| format!("            CONSTANT id: 40, constant_value: UInt64_3, constant_value_type: UInt16\n              EXPRESSION\n                FUNCTION id: 41, function_name: {name}, function_type: ordinary, result_type: UInt16\n                  ARGUMENTS\n                    LIST id: 42, nodes: 2\n                      CONSTANT id: 43, constant_value: UInt64_1, constant_value_type: UInt8\n                      CONSTANT id: 44, constant_value: UInt64_2, constant_value_type: UInt8");
        assert_eq!(read("UInt64", &operator("plus", &[stand_in(12, 50, "UInt8", 0), folded("plus")])), [of(&["UInt8"], &["UInt8", "UInt8"])]);
        assert_eq!(read("UInt64", &operator("plus", &[stand_in(12, 50, "UInt8", 0), folded("bitOr")])), [of(&["UInt8"], &["UInt16"])]);
        assert!(operands(&["Expression"], &[]).is_empty());
    }

    #[test]
    fn a_column_depends_on_a_parameter_where_the_tree_says_its_values_come_from_one() {
        for (what, tree, types, expected) in FLOWS {
            let lines: Vec<&str> = tree.lines().collect();
            assert_eq!(depends(&lines, types).as_deref(), Some(*expected), "{what}");
        }
        // What is no query's tree says nothing, and neither does one a line of which stands where no node can.
        assert_eq!(depends(&[], &[]), None);
        assert_eq!(depends(&["Expression"], &[]), None);
        let (_, tree, ..) = FLOWS[0];
        let parted = tree.replacen("alias: __table1", "alias: a\nb", 1);
        assert_eq!(depends(&parted.lines().collect::<Vec<_>>(), &["UInt64"]), None);
        // A list with a node more than it counts is one a name forged, and so is a query's second list of columns.
        let forged = tree.replacen("      COLUMN id: 2, column_name: id, result_type: UInt8, source_id: 3", "      COLUMN id: 2, column_name: id, result_type: UInt8, source_id: 3\n      CONSTANT id: 98, constant_value: UInt64_1, constant_value_type: UInt8", 1);
        assert_ne!(forged, tree);
        assert_eq!(depends(&forged.lines().collect::<Vec<_>>(), &["UInt64"]), None);
        let twice = tree.replacen("  PROJECTION\n", "  PROJECTION COLUMNS\n    id UInt8\n  PROJECTION\n", 1);
        assert_eq!(depends(&twice.lines().collect::<Vec<_>>(), &["UInt64"]), None);
        // An INTERPOLATE that computes with a parameter converts it inside the SELECT, which no column's type shows.
        let filled = "QUERY id: 0\n  PROJECTION COLUMNS\n    a UInt8\n  PROJECTION\n    LIST id: 1, nodes: 1\n      COLUMN id: 2, column_name: a, result_type: UInt8, source_id: 3\n  JOIN TREE\n    TABLE id: 3, table_name: app.t\n  INTERPOLATE\n    LIST id: 4, nodes: 1\n      INTERPOLATE id: 5\n        EXPRESSION\n          COLUMN id: 2, column_name: a, result_type: UInt8, source_id: 3\n        INTERPOLATE_EXPRESSION\n";
        let filled = format!("{filled}{}", stand_in(10, 6, "UInt64", 0));
        assert_eq!(depends(&filled.lines().collect::<Vec<_>>(), &["UInt64"]), None);
        assert_eq!(depends(&filled.lines().collect::<Vec<_>>(), &[]), Some(vec![false]));
        // A source the tree does not show, or one of a kind the engine does not know, may be a parameter's.
        let unknown = "QUERY id: 0\n  PROJECTION COLUMNS\n    a UInt8\n    b UInt8\n  PROJECTION\n    LIST id: 1, nodes: 2\n      COLUMN id: 2, column_name: a, result_type: UInt8, source_id: 9\n      COLUMN id: 4, column_name: b, result_type: UInt8, source_id: 3\n  JOIN TREE\n    TABLE id: 3, table_name: app.t";
        assert_eq!(depends(&unknown.lines().collect::<Vec<_>>(), &[]), Some(vec![true, false]));
        let other = unknown.replace("TABLE id: 3, table_name: app.t", "SOMETHING id: 3");
        assert_eq!(depends(&other.lines().collect::<Vec<_>>(), &[]), Some(vec![true, true]));
    }


    #[test]
    fn a_result_that_is_more_than_rows_or_written_otherwise_is_refused() {
        assert_eq!(unread(&["QUERY id: 0", "  PROJECTION COLUMNS", "    a UInt8"]), None);
        assert!(unread(&["QUERY id: 0, is_group_by_with_totals: 1", "  PROJECTION COLUMNS"]).unwrap().starts_with("WITH TOTALS returns its totals beside the rows"));
        assert!(unread(&["QUERY id: 0", "  SETTINGS max_threads=1 extremes=1"]).unwrap().contains("turns on extremes"));
        assert!(unread(&["QUERY id: 0", "  SETTINGS output_format_binary_encode_types_in_binary_format=1"]).unwrap().contains("output_format_binary_encode_types_in_binary_format"));
        // A setting that is off, another setting, and a subquery's own say nothing.
        assert_eq!(unread(&["QUERY id: 0", "  SETTINGS extremes=0 max_threads=1"]), None);
        assert_eq!(unread(&["QUERY id: 0", "  JOIN TREE", "    QUERY id: 3, is_subquery: 1", "      SETTINGS extremes=1"]), None);
    }

    fn read(tree: &str) -> Rows {
        let lines: Vec<&str> = tree.lines().collect();
        rows(&lines)
    }

    const AGGREGATE: &str = "QUERY id: 0\n  PROJECTION COLUMNS\n    n UInt64\n  PROJECTION\n    LIST id: 1, nodes: 1\n      FUNCTION id: 2, function_name: count, function_type: aggregate, result_type: UInt64\n  JOIN TREE\n    TABLE id: 3, alias: __table1, table_name: app.users";

    #[test]
    fn an_aggregate_with_no_group_by_is_one_row() {
        assert_eq!(read(AGGREGATE), Rows { at_most_one: true, one: true, aggregate: true });
        let limited = format!("{AGGREGATE}\n  LIMIT\n    CONSTANT id: 4, constant_value: UInt64_10, constant_value_type: UInt64");
        assert_eq!(read(&limited), Rows { at_most_one: true, one: true, aggregate: true });
        let one = format!("{AGGREGATE}\n  LIMIT\n    CONSTANT id: 4, constant_value: UInt64_1, constant_value_type: UInt64");
        assert_eq!(read(&one), Rows { at_most_one: true, one: true, aggregate: true });
    }

    #[test]
    fn what_may_drop_or_add_a_row_leaves_it_unproven() {
        // What may drop the aggregate's row leaves at most one, and what may add rows no bound.
        for (after, bounded) in [
            ("  GROUP BY\n    LIST id: 4, nodes: 1\n      CONSTANT id: 5, constant_value: Tuple_(), constant_value_type: Tuple()", false),
            ("  HAVING\n    FUNCTION id: 6, function_name: greater, function_type: ordinary, result_type: UInt8", true),
            ("  OFFSET\n    CONSTANT id: 13, constant_value: UInt64_0, constant_value_type: UInt64", true),
            ("  LIMIT\n    CONSTANT id: 4, constant_value: UInt64_0, constant_value_type: UInt64", true),
            ("  SETTINGS empty_result_for_aggregation_by_empty_set=1", true),
            ("  ORDER BY\n    LIST id: 6, nodes: 1\n      SORT id: 7, sort_direction: ASCENDING, with_fill: 1", false),
            ("  ORDER BY\n    LIST id: 6, nodes: 1\n      SORT id: 7, sort_direction: ASCENDING, with_fill: 0\n        FUNCTION id: 8, function_name: arrayJoin, function_type: ordinary, result_type: UInt8", false),
            ("  QUALIFY\n    FUNCTION id: 4, function_name: equals, function_type: ordinary, result_type: UInt8", true),
        ] {
            let found = read(&format!("{AGGREGATE}\n{after}"));
            assert_eq!((found.one, found.at_most_one), (false, bounded), "{after}");
        }
        assert_eq!(read(&AGGREGATE.replace("QUERY id: 0", "QUERY id: 0, is_group_by_with_totals: 1")), Rows::default());
        // A setting that drops rows, named with others, in the statement's clause or a subquery's;
        // any other setting leaves the row, and so does a window the statement names.
        for (after, one) in [
            ("  SETTINGS join_use_nulls=1 offset=1", false),
            ("  SETTINGS max_threads=2 additional_result_filter=n > 5", false),
            ("  JOIN TREE\n    QUERY id: 3, is_subquery: 1\n      SETTINGS limit=1", false),
            ("  SETTINGS join_use_nulls=1 max_threads=2", true),
            ("  SETTINGS limits=1 max_offset=2", true),
            ("  WINDOW\n    LIST id: 4, nodes: 1\n      WINDOW id: 5, alias: w, frame_type: RANGE", true),
            // A string a clause sets may hold a line break, and the settings after it stand on the next line.
            ("  SETTINGS log_comment=a\nb empty_result_for_aggregation_by_empty_set=1", false),
            // An aggregate's limit folded from a subquery's answer may be none.
            ("  LIMIT\n    CONSTANT id: 4, constant_value: UInt64_1, constant_value_type: UInt64\n      EXPRESSION\n        QUERY id: 5, is_subquery: 1", false),
        ] {
            assert_eq!(read(&format!("{AGGREGATE}\n{after}")).one, one, "{after}");
        }
        // Each shard of a distributed table answers for itself where the statement says so: nothing is bounded.
        assert_eq!(read(&format!("{AGGREGATE}\n  SETTINGS distributed_group_by_no_merge=1")), Rows::default());
        // A constant's text is no function's line.
        let quoted = AGGREGATE.replace("      FUNCTION id: 2, function_name: count, function_type: aggregate, result_type: UInt64", "      CONSTANT id: 2, constant_value: \\'x, function_type: aggregate\\', constant_value_type: String");
        assert_eq!(read(&quoted), Rows::default());
        // An arrayJoin in what the aggregate reads multiplies its input, not its row.
        let read_from = format!("{AGGREGATE}\n  WHERE\n    FUNCTION id: 9, function_name: arrayJoin, function_type: ordinary, result_type: UInt8");
        assert!(read(&read_from).one);
        // An arrayJoin in the list makes several rows of the one, and an aggregate inside a
        // subquery is the subquery's.
        let joined = AGGREGATE.replace("      FUNCTION id: 2, function_name: count, function_type: aggregate, result_type: UInt64", "      FUNCTION id: 2, function_name: count, function_type: aggregate, result_type: UInt64\n      FUNCTION id: 7, function_name: arrayJoin, function_type: ordinary, result_type: UInt8");
        assert_eq!(read(&joined), Rows::default());
        let inner = "QUERY id: 0\n  PROJECTION\n    LIST id: 1, nodes: 1\n      CONSTANT id: 2, constant_value: UInt64_5, constant_value_type: Nullable(UInt64)\n        EXPRESSION\n          QUERY id: 3, is_subquery: 1\n            PROJECTION\n              LIST id: 4, nodes: 1\n                FUNCTION id: 5, function_name: count, function_type: aggregate, result_type: UInt64\n  JOIN TREE\n    TABLE id: 10, table_name: app.users";
        assert_eq!(read(inner), Rows::default());
        // A view that aggregates is a table to the statement that reads it.
        assert_eq!(read("QUERY id: 0\n  PROJECTION\n    LIST id: 1, nodes: 1\n      COLUMN id: 2, column_name: n, result_type: UInt64, source_id: 3\n  JOIN TREE\n    TABLE id: 3, alias: __table1, table_name: app.counted"), Rows::default());
    }

    #[test]
    fn a_limit_of_one_is_at_most_one_row() {
        let limited = "QUERY id: 0\n  PROJECTION\n    LIST id: 1, nodes: 1\n      COLUMN id: 2, column_name: id, result_type: UInt64, source_id: 3\n  JOIN TREE\n    TABLE id: 3, table_name: app.users\n  LIMIT\n    CONSTANT id: 4, constant_value: UInt64_1, constant_value_type: UInt64";
        assert_eq!(read(limited), Rows { at_most_one: true, one: false, aggregate: false });
        // A limit folded from an expression is not the statement's to fix: a parameter as the
        // limit is written as a cast when the tree is asked, and a subquery's answer is computed
        // as the tree is built. The tree shows under the value what it was folded from.
        for folded in ["      EXPRESSION\n        FUNCTION id: 5, function_name: CAST, function_type: ordinary, result_type: UInt64", "      EXPRESSION\n        QUERY id: 5, is_subquery: 1"] {
            assert_eq!(read(&format!("{limited}\n{folded}")), Rows::default());
        }
        assert_eq!(read(&limited.replace("QUERY id: 0", "QUERY id: 0, is_limit_with_ties: 1")), Rows::default());
        assert_eq!(read(&limited.replace("UInt64_1,", "UInt64_2,")), Rows::default());
        // A set operation's root is no query, and neither is text the engine does not know.
        assert_eq!(read("UNION id: 0, union_mode: UNION_ALL\n  QUERIES\n    LIST id: 1, nodes: 2"), Rows::default());
        assert_eq!(read(""), Rows::default());
    }

    /// The server's tree, of ClickHouse 26.9, of `SELECT count() AS n, 'function_name: arrayJoin,' AS s FROM users WHERE name NOT IN ('retry with limit=5', 'with_fill: 1')`.
    const TEXTS: &str = r#"QUERY id: 0
  PROJECTION COLUMNS
    n UInt64
    s String
  PROJECTION
    LIST id: 1, nodes: 2
      FUNCTION id: 2, function_name: count, function_type: aggregate, result_type: UInt64
      CONSTANT id: 3, constant_value: 'function_name: arrayJoin,', constant_value_type: String
  JOIN TREE
    TABLE id: 4, alias: __table1, table_name: default.users
  WHERE
    FUNCTION id: 5, function_name: notIn, function_type: ordinary, result_type: UInt8
      ARGUMENTS
        LIST id: 6, nodes: 2
          COLUMN id: 7, column_name: name, result_type: String, source_id: 4
          CONSTANT id: 8, constant_value: Tuple_('retry with limit=5', 'with_fill: 1'), constant_value_type: Tuple(String, String)"#;

    #[test]
    fn a_text_the_statement_writes_is_no_setting_no_sort_and_no_function() {
        assert_eq!(read(TEXTS), Rows { at_most_one: true, one: true, aggregate: true });
        let choices = choices(&TEXTS.lines().collect::<Vec<_>>());
        assert_eq!(choices, [None, None]);
    }

    #[test]
    fn a_setting_is_what_the_tree_s_settings_clauses_set_it_to() {
        let set = |tree: &str| setting(&tree.lines().collect::<Vec<_>>(), "cast_keep_nullable");
        let query = |settings: &str| format!("QUERY id: 0\n  PROJECTION COLUMNS\n    n UInt8\n  PROJECTION\n    LIST id: 1, nodes: 1\n      CONSTANT id: 2, constant_value: UInt64_1, constant_value_type: UInt8\n  JOIN TREE\n    TABLE id: 3, table_name: system.one{settings}");
        // Off, and on in a clause, which a text another setting is given may only seem to be.
        assert_eq!(set(&query("\n  SETTINGS cast_keep_nullable=0")), Some(false));
        assert_eq!(set(&query("\n  SETTINGS max_threads=1 cast_keep_nullable=1")), Some(true));
        assert_eq!(set(&query("\n  SETTINGS cast_keep_nullable=0 log_comment=x cast_keep_nullable=1")), Some(true));
        // A subquery's own clause, off and on.
        let inner = |value: &str| query("").replace("    TABLE id: 3, table_name: system.one", &format!("    QUERY id: 3, alias: __table1, is_subquery: 1\n      PROJECTION COLUMNS\n        n UInt8\n      PROJECTION\n        LIST id: 4, nodes: 1\n          CONSTANT id: 5, constant_value: UInt64_1, constant_value_type: UInt8\n      JOIN TREE\n        TABLE id: 6, table_name: system.one\n      SETTINGS cast_keep_nullable={value}"));
        assert_eq!(set(&inner("0")), Some(false));
        assert_eq!(set(&inner("1")), Some(true));
        // Another setting of a name it begins, a text it holds, and none at all say nothing.
        assert_eq!(set(&query("\n  SETTINGS cast_keep_nullable_x=1")), Some(false));
        assert_eq!(set(&query("")), Some(false));
        // A text with a line break in it parts the clause's line, and what follows reads as no tree's.
        assert_eq!(set(&query("\n  SETTINGS log_comment=a\nb cast_keep_nullable=0")), None);
        // The statement's own clause, and no subquery's.
        let count = |tree: &str| clauses(&tree.lines().collect::<Vec<_>>());
        assert_eq!((count(&query("")), count(&query("\n  SETTINGS max_threads=1")), count(&inner("1")), count(&format!("{}\n  SETTINGS max_threads=1", inner("1")))), (Some(0), Some(1), Some(0), Some(1)));
        let union = "UNION id: 0, union_mode: UNION_ALL\n  QUERIES\n    LIST id: 1, nodes: 1\n      QUERY id: 2\n        PROJECTION\n          LIST id: 3, nodes: 0\n        SETTINGS max_threads=1";
        assert_eq!(count(union), Some(1));
    }

    /// The server's tree before it reads any name, of ClickHouse 26.9, of `WITH 1 AS w SELECT count() "row count", id, t.n, n AS m, * EXCEPT (s), t.*, COLUMNS('i'), untuple(tup), tup.a, 2, 'x, alias: y', (n + 1 AS k) FROM t LIMIT 3`.
    const PARSED: &str = r#"QUERY id: 0
  WITH
    LIST id: 1, nodes: 1
      CONSTANT id: 2, alias: w, constant_value: UInt64_1, constant_value_type: UInt8
  PROJECTION
    LIST id: 3, nodes: 12
      FUNCTION id: 4, alias: row count, function_name: count, function_type: ordinary
      IDENTIFIER id: 5, identifier: id
      IDENTIFIER id: 6, identifier: t.n
      IDENTIFIER id: 7, alias: m, identifier: n
      MATCHER id: 8, matcher_type: ASTERISK
        LIST id: 9, nodes: 1
          EXCEPT COLUMN TRANSFORMER id: 10, except_transformer_type: COLUMN_LIST, identifiers: s
      MATCHER id: 11, matcher_type: ASTERISK, qualified_identifier: t
      MATCHER id: 12, matcher_type: COLUMNS_REGEXP, columns_pattern: i
      FUNCTION id: 13, function_name: untuple, function_type: ordinary
        ARGUMENTS
          LIST id: 14, nodes: 1
            IDENTIFIER id: 15, identifier: tup
      IDENTIFIER id: 16, identifier: tup.a
      CONSTANT id: 17, constant_value: UInt64_2, constant_value_type: UInt8
      CONSTANT id: 18, constant_value: 'x, alias: y', constant_value_type: String
      FUNCTION id: 19, alias: k, function_name: plus, function_type: ordinary
        ARGUMENTS
          LIST id: 20, nodes: 2
            IDENTIFIER id: 21, identifier: n
            CONSTANT id: 22, constant_value: UInt64_1, constant_value_type: UInt8
  JOIN TREE
    IDENTIFIER id: 23, identifier: t
  LIMIT
    CONSTANT id: 24, constant_value: UInt64_3, constant_value_type: UInt8"#;

    #[test]
    fn an_item_names_its_column_where_the_parse_gives_it_an_alias_or_reads_a_column() {
        use Item::{Named, Star, Unnamed};
        let read = |tree: &str| items(&tree.lines().collect::<Vec<_>>());
        // An alias with AS or without, a column as it is, any star, and what neither names; the WITH's alias is no item.
        assert_eq!(read(PARSED), Some(vec![Named, Named, Named, Named, Star, Star, Star, Star, Named, Unnamed, Unnamed, Named]));
        // A set operation's columns are its first query's.
        let union = format!("UNION id: 0, union_mode: UNION_ALL\n  QUERIES\n    LIST id: 30, nodes: 2\n{}\n      QUERY id: 31\n        PROJECTION\n          LIST id: 32, nodes: 1\n            IDENTIFIER id: 33, identifier: id", PARSED.lines().map(|line| format!("      {line}")).collect::<Vec<_>>().join("\n"));
        assert_eq!(read(&union).map(|items| items.len()), Some(12));
        // What is no tree says nothing.
        assert_eq!(read("Expression"), None);
        assert_eq!(read(&PARSED.replacen("alias: row count", "alias: row\ncount", 1)), None);
    }
}
