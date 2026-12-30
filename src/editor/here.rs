//! What can be named where the cursor is: the columns in sight there, each behind its table's
//! name where a plain one could be another's; the values that a column can have; the condition of
//! a JOIN; and, in a SELECT that hasn't come to its FROM, every table's columns.

use std::collections::{BTreeSet, HashMap};

use super::complete::{EXCLUDED, Found, Suggestion, SuggestionKind, condition, in_upsert, keys_of};
use super::matching::{How, Typed};
use super::scope::{Named, Scope, Tables, innermost_open, is, is_any};
use super::sql::{Dialect, Kind, Token};
use super::values::{self, Compared};

/// A place in a statement: after `before`, which are the first of its `words`.
pub struct Here<'a> {
    pub text: &'a str,
    pub words: &'a [&'a Token],
    pub before: &'a [&'a Token],
    /// The query it's in.
    pub block: usize,
    pub scope: &'a Scope,
    pub tables: &'a Tables<'a>,
    pub dialect: Dialect,
}

/// The values a column can only have.
pub struct Choices {
    pub column: String,
    pub values: Vec<String>,
}

/// Keywords that begin a part of a statement.
const PARTS: [&str; 14] = [
    "BY",
    "FROM",
    "HAVING",
    "INTO",
    "JOIN",
    "LIMIT",
    "ON",
    "RETURNING",
    "SELECT",
    "SET",
    "UPDATE",
    "USING",
    "VALUES",
    "WHERE",
];

impl Here<'_> {
    /// The columns that can be named. A plain name where only one table of the query has it, as
    /// databases refuse one that two have (`id`): those are offered as `o.id` and `c.id`.
    pub fn columns(&self, typed: &Typed) -> Vec<Found> {
        let schema = self.tables.schema;
        let plain = |name: &str, how: How, detail: &str| Found {
            how,
            item: Suggestion::new(self.dialect.identifier(name), SuggestionKind::Column, detail),
        };
        if let Some(table) = self.only_table() {
            let fitting = table.columns(schema).iter().filter_map(|(n, _)| Some((n, typed.how(n)?)));
            return fitting.map(|(name, how)| plain(name, how, &table.table)).collect();
        }
        let mut queries = self.scope.by_query(self.block);
        // Two tables are matched by a name both have; and where it names none yet, the ones there
        // are may not be in sight.
        let plain_only = queries.is_empty() || is_any(self.text, self.before_list(), &["USING"]);
        if queries.is_empty() {
            queries.push((self.block, self.scope.tables.iter().collect()));
        }
        let row = self.upserted();
        let mut out = Vec::new();
        // The names that the queries nearer have, which mean theirs.
        let mut nearer = BTreeSet::new();
        for (block, tables) in &queries {
            let merged = if plain_only { None } else { self.scope.merged(self.text, self.words, *block) };
            let (mut read, mut rest): (Vec<&Named>, Vec<&Named>) =
                tables.iter().copied().partition(|t| !t.is_into());
            if row.first().is_some_and(|t| t.is_in(*block)) {
                if self.dialect == Dialect::Mysql {
                    read.splice(0..0, row.iter());
                } else {
                    // What the row was to be is all that's left of the query that gave it.
                    read = row.iter().collect();
                }
                rest.clear();
            }
            let fitting = |table: &Named| -> Vec<(String, How)> {
                let columns = table.columns(schema).iter();
                columns.filter_map(|(n, _)| Some((n.clone(), typed.how(n)?))).collect()
            };
            let read: Vec<(&Named, Vec<(String, How)>)> = read.into_iter().map(|t| (t, fitting(t))).collect();
            let mut have: HashMap<String, usize> = HashMap::new();
            for (name, _) in read.iter().flat_map(|(_, columns)| columns) {
                *have.entry(name.to_lowercase()).or_default() += 1;
            }
            let mut offered = BTreeSet::new();
            for (table, columns) in &read {
                let detail = if table.is_new_row() { "new row" } else { &table.table };
                let called = table.called();
                for (name, how) in columns {
                    let lower = name.to_lowercase();
                    let one = have[&lower] == 1 || merged.as_ref().is_none_or(|m| m.contains(&lower));
                    if (one || called.is_none()) && !nearer.contains(&lower) {
                        if offered.insert(lower) {
                            out.push(plain(name, *how, detail));
                        }
                    } else if let Some(called) = called.filter(|_| !plain_only) {
                        let text = format!("{called}.{}", self.dialect.identifier(name));
                        let item = Suggestion::new(text, SuggestionKind::Column, detail);
                        out.push(Found { how: *how, item });
                    }
                }
            }
            nearer.extend(have.into_keys());
            // INSERT INTO's own, which its SELECT can't name, but may well have the like of.
            for table in rest {
                for (name, how) in fitting(table) {
                    if nearer.insert(name.to_lowercase()) {
                        out.push(plain(&name, how, &table.table));
                    }
                }
            }
        }
        out
    }

    /// The one table whose columns can come here, by their names alone: what an UPDATE's SET
    /// gives values to, and what ON CONFLICT is about.
    fn only_table(&self) -> Option<&Named> {
        let conflict = is(self.text, self.before_list(), "CONFLICT");
        let set = self.gives_a_value(self.before);
        if conflict || set && (self.in_upsert() || self.in_duplicate_key()) {
            return self.scope.inserted_into();
        }
        match self.dialect {
            // Its UPDATE can change several.
            Dialect::Mysql => None,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => {
                self.scope.updated(self.text, self.words, self.block).filter(|_| set)
            }
        }
    }

    /// The word before the bracket that this is in a list in, or before this.
    fn before_list(&self) -> Option<&&Token> {
        let open = innermost_open(self.text, self.before).unwrap_or(self.before.len());
        open.checked_sub(1).and_then(|i| self.before.get(i))
    }

    /// Whether a column that's given a value comes after `before`: `set total = 1, `, `set (a, `.
    fn gives_a_value(&self, before: &[&Token]) -> bool {
        let Some(last) = before.len().checked_sub(1) else { return false };
        let sets = |i: usize| {
            let duplicate = i > 0 && is(self.text, before.get(i - 1), "KEY");
            is(self.text, before.get(i), "SET") || is(self.text, before.get(i), "UPDATE") && duplicate
        };
        if sets(last) {
            return true;
        }
        let blocks = &self.scope.blocks;
        let own = blocks.at(before.len());
        if is(self.text, before.get(last), ",") {
            let part = (0..last).rev().find(|i| {
                blocks.at(*i) == own
                    && before[*i].kind == Kind::Keyword
                    && is_any(self.text, before.get(*i), &PARTS)
            });
            if let Some(part) = part {
                return sets(part);
            }
        }
        // In brackets with nothing but names, that come where one name would.
        let Some(open) = innermost_open(self.text, before).filter(|open| *open > 0) else { return false };
        let names = |t: &&&Token| matches!(t.kind, Kind::Word | Kind::Quoted) || is(self.text, Some(*t), ",");
        before[open + 1..].iter().all(|t| names(&t)) && self.gives_a_value(&before[..open])
    }

    fn in_upsert(&self) -> bool {
        in_upsert(self.text, self.before, self.dialect)
    }

    /// Whether it's in MySQL's `ON DUPLICATE KEY UPDATE`.
    fn in_duplicate_key(&self) -> bool {
        let at = |i: usize, word: &str| is(self.text, self.before.get(i), word);
        self.dialect == Dialect::Mysql
            && (0..self.before.len())
                .any(|i| at(i, "ON") && at(i + 1, "DUPLICATE") && at(i + 2, "KEY") && at(i + 3, "UPDATE"))
    }

    /// Where an upsert says what to do about a row that's there: that row, and the one that was
    /// to go in, where a plain name could be either's.
    fn upserted(&self) -> Vec<Named> {
        let upsert = self.in_upsert();
        let Some(row) = self.scope.inserted_into().filter(|_| upsert || self.in_duplicate_key()) else {
            return Vec::new();
        };
        let mut rows = vec![row.clone()];
        match self.dialect {
            Dialect::Postgres => rows.push(row.new_row(EXCLUDED)),
            // These read a plain one as the row that's there. MySQL's other row is among the
            // tables if it has a name.
            Dialect::Sqlite | Dialect::Duckdb | Dialect::Mysql | Dialect::Clickhouse => {}
        }
        rows
    }

    /// The columns of every table, for a query that has a SELECT and names no table yet, and
    /// whether that's what this is in. Each name once, with the tables that have it.
    pub fn supposed(&self, typed: &Typed) -> Option<Vec<Found>> {
        let query = self.scope.blocks.query_of(self.text, self.words, self.block)?;
        if self.scope.tables.iter().any(|t| t.is_in(query) && !t.is_into()) {
            return None;
        }
        let mut with: Vec<_> = self.tables.with.values().map(|w| (w.name.as_str(), &w.columns[..])).collect();
        with.sort_unstable();
        let mut found: Vec<(How, &str, &str, usize)> = Vec::new();
        let mut places: HashMap<String, usize> = HashMap::new();
        for (table, columns) in with.into_iter().chain(self.tables.schema.all_columns()) {
            for (name, _) in columns {
                let Some(how) = typed.how(name).filter(|how| *how <= How::Words) else { continue };
                let at = *places.entry(name.to_lowercase()).or_insert(found.len());
                match found.get_mut(at) {
                    Some((.., tables)) => *tables += 1,
                    None => found.push((how, name, table, 1)),
                }
            }
        }
        let item = |(how, name, table, tables): (How, &str, &str, usize)| {
            let detail = match tables {
                1 => table.to_owned(),
                n => format!("{table} and {} more", n - 1),
            };
            Found {
                how,
                item: Suggestion::new(self.dialect.identifier(name), SuggestionKind::Column, detail),
            }
        };
        Some(found.into_iter().map(item).collect())
    }

    /// What a value here is compared with, if it's a column that can only have certain ones.
    /// Second, the table whose definition would say, while that isn't read.
    pub fn choices(&self) -> (Option<Choices>, Option<String>) {
        let Some(compared) = values::compared(self.text, self.before) else { return (None, None) };
        let schema = self.tables.schema;
        let has =
            |t: &&Named| t.columns(schema).iter().any(|(n, _)| n.eq_ignore_ascii_case(&compared.column));
        let tables: Vec<&Named> = match &compared.of {
            Some(of) => {
                let excluded = of.eq_ignore_ascii_case(EXCLUDED) && self.in_upsert();
                let new = self.scope.inserted_into().filter(|_| excluded);
                self.scope.find(of, self.block, schema).or(new).into_iter().collect()
            }
            None => {
                let upserts = self.in_upsert() || self.in_duplicate_key();
                let queries = self.scope.by_query(self.block).into_iter();
                let near = queries.map(|(_, tables)| {
                    let read = tables.into_iter().filter(|t| !t.is_into() || upserts);
                    read.filter(has).collect::<Vec<_>>()
                });
                near.into_iter().find(|tables| !tables.is_empty()).unwrap_or_default()
            }
        };
        let mut listed: Option<Vec<String>> = None;
        for table in tables {
            let (values, unread) = self.values_of(table, &compared);
            if unread.is_some() {
                return (None, unread);
            }
            // Two that have it can have other values each.
            if values.is_empty() || listed.as_ref().is_some_and(|l| *l != values) {
                return (None, None);
            }
            listed = Some(values);
        }
        (listed.map(|values| Choices { column: compared.column, values }), None)
    }

    fn values_of(&self, table: &Named, compared: &Compared) -> (Vec<String>, Option<String>) {
        let schema = self.tables.schema;
        let mut columns = table.columns(schema).iter();
        let type_name = columns.find(|(n, _)| n.eq_ignore_ascii_case(&compared.column)).map(|(_, t)| t);
        let of_type = type_name.map(|t| values::of_type(t, self.dialect)).unwrap_or_default();
        if !of_type.is_empty() || table.own.is_some() || !schema.knows_table(&table.table) {
            return (of_type, None);
        }
        match schema.values_of(&table.table) {
            Some(columns) => {
                (columns.get(&compared.column.to_lowercase()).cloned().unwrap_or_default(), None)
            }
            None => (Vec::new(), Some(table.table.clone())),
        }
    }

    /// Right after the ON of a JOIN: what a foreign key says joins that table with each before
    /// it. Second, the table whose keys aren't read yet.
    pub fn conditions(&self) -> (Vec<Suggestion>, Option<String>) {
        let joined = self.scope.joined_on(self.text, self.words, self.before.len());
        let Some((joined, earlier)) = joined.filter(|(joined, _)| joined.own.is_none()) else {
            return (Vec::new(), None);
        };
        let schema = self.tables.schema;
        let Some(other) = joined.called() else { return (Vec::new(), None) };
        let mut out: Vec<Suggestion> = Vec::new();
        for table in earlier.into_iter().filter(|t| t.own.is_none()) {
            let Some(here) = table.called() else { continue };
            for key in keys_of(schema, &table.table) {
                if key.other.eq_ignore_ascii_case(&joined.table) {
                    let text = condition(&key, other, here, self.dialect);
                    let item = Suggestion::new(text, SuggestionKind::Join, "foreign key");
                    if !out.contains(&item) {
                        out.push(item);
                    }
                }
            }
        }
        // Its definition has the keys both ways.
        let unread = schema.knows_table(&joined.table) && schema.values_of(&joined.table).is_none();
        (out, unread.then(|| joined.table.clone()))
    }
}
