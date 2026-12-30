//! A table's structure, for the structure view (WS-9): its columns, indexes,
//! foreign keys, checks and triggers, the keys elsewhere that point at it, and
//! its DDL. Each line of the DDL knows which of those it defines, so pointing
//! at one lights up the other.
//!
//! PostgreSQL has no SHOW CREATE TABLE, so its DDL is rebuilt from the catalog
//! as pg_dump writes it, with the keys inside CREATE TABLE and without what
//! pg_dump adds to restore a whole database: SET lines, the owner and grants.
//! MySQL's is SHOW CREATE TABLE's, with the triggers after it. SQLite's is the
//! text as it was written, with its indexes and triggers.
//!
//! Everything here only reads.

use super::browse::{Dialect, TableRef};
use super::routines::Object;
use super::{Failure, Session};
use crate::editor::sql::{self, Kind, Token};
use crate::editor::values;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Structure {
    pub columns: Vec<ColumnDef>,
    pub indexes: Vec<Index>,
    pub foreign_keys: Vec<ForeignKey>,
    /// Foreign keys on other tables (or this one) that point at this table.
    pub referenced_by: Vec<Reference>,
    pub checks: Vec<Check>,
    /// The values of each column whose type is one that only has a name (PostgreSQL's enums), in
    /// the type's order. The other databases' types list theirs themselves.
    pub choices: Vec<(String, Vec<String>)>,
    pub triggers: Vec<Trigger>,
    /// The DDL, ready to copy or run.
    pub ddl: String,
    /// What each line of the DDL defines, line by line.
    pub lines: Vec<Vec<Item>>,
    /// Where the DDL comes from: "rebuilt from pg_catalog".
    pub source: &'static str,
    /// The database, as what's said about it names it: "MariaDB".
    pub server: &'static str,
    /// Facts for beside the switch: "312 kB on disk", "InnoDB".
    pub details: Vec<String>,
    /// SQLite: whether this connection enforces foreign keys.
    pub foreign_keys_enforced: Option<bool>,
    /// A view, which has a definition and no keys of its own.
    pub is_view: bool,
    /// Views that read this table, and the columns they use: a schema change
    /// may have to drop and recreate them, or be refused because of them.
    pub views: Vec<Dependent>,
    /// SQLite: the CREATE TABLE as written, which a rebuild edits.
    pub create_sql: Option<String>,
    /// How ClickHouse keeps the rows.
    pub storage: Option<Storage>,
    /// A ClickHouse dictionary, which has columns and none of the rest.
    pub dictionary: bool,
}

/// How a ClickHouse table keeps its rows, or a materialized view those it makes
/// (design/clickhouse.html).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Storage {
    /// "Engine", "Sorted by", "Split by", "Rows deleted at"…, in order.
    pub facts: Vec<(&'static str, String)>,
    /// What the rows are in the order of, first to last: the column, by its place, or nothing for
    /// an expression. Those are marked SORT and not PK, as two rows can have the same.
    pub sorted_by: Vec<Option<usize>>,
    /// The columns that say which partition a row is in, by their place.
    pub split_by: Vec<usize>,
    /// The engine, by its name alone: "ReplacingMergeTree".
    pub engine: String,
    /// The columns the table is kept by, by their place, each with how. They stay as they are.
    pub held: Vec<(usize, Hold)>,
    /// What the server couldn't start without it, as a dictionary that's filled from it: it can't
    /// be renamed or deleted.
    pub needed_by: Vec<String>,
    /// The materialized views that put their rows in it, by its name.
    pub filled_by: Vec<Filler>,
    /// How many seconds a deleted table can be brought back for, where it can.
    pub undrop: Option<u64>,
}

/// How a ClickHouse table is kept by one of its columns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Hold {
    Sorted,
    Split,
    Sampled,
    /// What its engine goes by: which row is the last one, or which numbers are added up.
    Engine,
    /// When rows, or values, are deleted.
    Ttl,
    /// It's in a projection, by its name.
    Projection(String),
}

/// A view that reads a table.
#[derive(Clone, Debug, PartialEq)]
pub struct Dependent {
    /// As SQL, quoted and qualified where need be.
    pub name: String,
    pub label: String,
    /// The table's columns it names.
    pub uses: Vec<String>,
    /// Its CREATE VIEW, to put it back (PostgreSQL and SQLite).
    pub definition: String,
    pub materialized: bool,
    /// The table a materialized one puts its rows in, where that's not one of its own (ClickHouse).
    pub into: Option<String>,
}

/// A materialized view that puts its rows in a table (ClickHouse).
#[derive(Clone, Debug, PartialEq)]
pub struct Filler {
    /// As SQL, quoted and with its database.
    pub name: String,
    pub label: String,
    /// Its columns, which go in those by the same names.
    pub columns: Vec<String>,
}

/// Something the lists show and DDL lines define.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Item {
    Column(usize),
    Index(usize),
    ForeignKey(usize),
    Check(usize),
    Trigger(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    /// Part of the primary key, which in SQLite may be the rowid and have no index.
    pub primary_key: bool,
    /// The default, as SQL.
    pub default: Option<String>,
    /// How the database fills it by itself, when it does.
    pub automatic: Option<&'static str>,
    pub comment: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexKind {
    PrimaryKey,
    /// Backs a UNIQUE constraint.
    UniqueKey,
    Index,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    pub name: String,
    /// As the index has them: "signed_up DESC", "lower(email)".
    pub columns: String,
    /// The plain columns it covers, in order.
    pub covers: Vec<String>,
    pub unique: bool,
    pub kind: IndexKind,
    /// "btree", "BTREE"; SQLite has only the one kind.
    pub method: Option<String>,
    /// Its CREATE INDEX, where the database keeps one (PostgreSQL, SQLite).
    pub definition: Option<String>,
    /// The rows it covers, when not all: "deleted_at IS NULL" (PostgreSQL and
    /// SQLite; MySQL has no such indexes).
    pub condition: Option<String>,
}

impl Index {
    /// Its columns as plain names, each with whether it's descending, when
    /// that's all it is: no expressions, prefixes or operator classes. Only an
    /// index like that is changed in the builder.
    pub fn plain_columns(&self) -> Option<Vec<(String, bool)>> {
        let parts: Vec<&str> = self.columns.split(", ").collect();
        if self.covers.is_empty() || parts.len() != self.covers.len() {
            return None;
        }
        parts
            .iter()
            .zip(&self.covers)
            .map(|(part, name)| {
                let (base, desc) = match part.strip_suffix(" DESC") {
                    Some(base) => (base, true),
                    None => (*part, false),
                };
                let base = base.trim();
                let unquoted = base.trim_matches(|c| c == '"' || c == '`');
                (unquoted == name).then(|| (name.clone(), desc))
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ForeignKey {
    /// SQLite's are unnamed unless written with CONSTRAINT.
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub target: TableRef,
    /// The target as the tables list names it.
    pub target_label: String,
    pub target_columns: Vec<String>,
    pub on_update: String,
    pub on_delete: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Reference {
    pub name: Option<String>,
    pub table: TableRef,
    pub label: String,
    /// Its columns that point here.
    pub columns: Vec<String>,
    /// This table's columns they point at, in the same order.
    pub refers_to: Vec<String>,
    /// What deleting a row here does to the rows pointing at it: "NO ACTION",
    /// "RESTRICT", "CASCADE", "SET NULL" or "SET DEFAULT".
    pub on_delete: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub name: Option<String>,
    pub expression: String,
    /// The column it's on, when it's about just one.
    pub column: Option<String>,
    /// MariaDB: written in its column's definition, named after it, so it
    /// can't be dropped or changed on its own (a JSON column's is one).
    pub in_column: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Trigger {
    pub name: String,
    /// "BEFORE", "AFTER" or "INSTEAD OF".
    pub timing: String,
    /// "INSERT, UPDATE OF name"
    pub events: String,
    /// Fires for each row, not once per statement.
    pub each_row: bool,
    /// What it does: the function it runs (PostgreSQL), or its body, on one line.
    pub action: String,
    /// PostgreSQL: the function it runs, whose code isn't the table's.
    pub function: Option<Object>,
    pub enabled: bool,
    /// Its CREATE TRIGGER, to put it back after the table changes under it.
    pub definition: String,
    /// The table's columns it fires on or names in its code.
    pub uses: Vec<String>,
}

impl Structure {
    /// The columns that can only have certain texts, and those: what their types list, or a check
    /// that says no more than that. It's as the table is defined, never what's in its rows.
    pub fn allowed(&self, dialect: Dialect) -> Vec<(String, Vec<String>)> {
        let of_type = self.columns.iter().map(|c| (c.name.clone(), values::of_type(&c.type_name, dialect)));
        let mut all: Vec<(String, Vec<String>)> =
            self.choices.iter().cloned().chain(of_type).filter(|(_, values)| !values.is_empty()).collect();
        for (column, listed) in self.checks.iter().filter_map(|c| values::of_check(&c.expression, dialect)) {
            match all.iter_mut().find(|(name, _)| name.eq_ignore_ascii_case(&column)) {
                // It has to pass them all.
                Some((_, values)) => values.retain(|value| listed.contains(value)),
                None => all.push((column, listed)),
            }
        }
        all
    }

    /// The DDL lines that define `item`, 0-based.
    pub fn lines_of(&self, item: Item) -> impl Iterator<Item = usize> + '_ {
        self.lines.iter().enumerate().filter(move |(_, items)| items.contains(&item)).map(|(i, _)| i)
    }
}

pub async fn structure(session: &Session, table: &TableRef) -> Result<Structure, Failure> {
    session.catalog().structure(table).await
}

/// DDL being written, line by line, each with what it defines.
#[derive(Default)]
pub(super) struct Ddl(Vec<(String, Vec<Item>)>);

impl Ddl {
    pub(super) fn add(&mut self, text: &str, items: &[Item]) {
        for line in text.split('\n') {
            self.0.push((line.trim_end_matches('\r').to_owned(), items.to_vec()));
        }
    }

    /// An empty line between statements, unless there's one already.
    pub(super) fn gap(&mut self) {
        if self.0.last().is_some_and(|(text, _)| !text.is_empty()) {
            self.0.push((String::new(), Vec::new()));
        }
    }

    pub(super) fn finish(mut self) -> (String, Vec<Vec<Item>>) {
        while self.0.last().is_some_and(|(text, _)| text.is_empty()) {
            self.0.pop();
        }
        let text = self.0.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join("\n");
        (text, self.0.into_iter().map(|(_, items)| items).collect())
    }
}

// ---------- PostgreSQL ----------

pub(super) type PgColumn = (String, String, String, bool, Option<String>, String, String, Option<String>);
pub(super) type PgTrigger = (String, String, String, i32, Vec<String>, String, String, String, String, i64);
pub(super) type PgReference = (String, String, String, Vec<String>, Vec<String>, String);
pub(super) type MysqlIndex =
    (String, i64, Option<String>, Option<String>, String, Option<i64>, Option<String>);
pub(super) type PgConstraint = (
    String,
    String,
    String,
    String,
    Vec<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Vec<String>,
    String,
    String,
);

/// Adds the table's comment and triggers, and finishes.
pub(super) fn finish_pg(
    mut s: Structure,
    mut ddl: Ddl,
    relation: &str,
    comment: Option<String>,
    triggers: &[String],
    size: String,
) -> Structure {
    if let Some(comment) = comment {
        ddl.gap();
        let what = if s.is_view { "VIEW" } else { "TABLE" };
        ddl.add(&format!("COMMENT ON {what} {relation} IS {};", literal(&comment)), &[]);
    }
    if !triggers.is_empty() {
        ddl.gap();
    }
    for (i, def) in triggers.iter().enumerate() {
        ddl.add(&format!("{def};"), &[Item::Trigger(i)]);
    }
    (s.ddl, s.lines) = ddl.finish();
    // A view keeps no rows of its own; a materialized view does, but it's listed as a view.
    if !s.is_view {
        s.details = vec![format!("{size} on disk")];
    }
    s
}

/// When a trigger fires, and on what, from its `tgtype` bits and UPDATE OF columns.
pub(super) fn pg_trigger_kind(kind: i32, of: &[String]) -> (String, String) {
    let timing = if kind & 64 != 0 {
        "INSTEAD OF"
    } else if kind & 2 != 0 {
        "BEFORE"
    } else {
        "AFTER"
    };
    let mut events = Vec::new();
    if kind & 4 != 0 {
        events.push("INSERT".to_owned());
    }
    if kind & 16 != 0 {
        events.push(if of.is_empty() { "UPDATE".to_owned() } else { format!("UPDATE OF {}", of.join(", ")) });
    }
    if kind & 8 != 0 {
        events.push("DELETE".to_owned());
    }
    if kind & 32 != 0 {
        events.push("TRUNCATE".to_owned());
    }
    (timing.to_owned(), events.join(", "))
}

pub(super) fn pg_action(code: &str) -> String {
    match code {
        "r" => "RESTRICT",
        "c" => "CASCADE",
        "n" => "SET NULL",
        "d" => "SET DEFAULT",
        _ => "NO ACTION",
    }
    .to_owned()
}

/// The columns part of a CREATE INDEX: what's in the brackets after USING.
pub(super) fn index_columns(def: &str) -> Option<String> {
    let after = &def[def.find(" USING ")?..];
    let open = after.find('(')?;
    let mut depth = 0;
    for (i, c) in after[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(after[open + 1..open + i].to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

/// A partial index's condition, from its CREATE INDEX as PostgreSQL or SQLite
/// keeps it: what follows WHERE after the columns' brackets, without the one
/// pair of brackets PostgreSQL puts round it.
pub fn index_condition(def: &str) -> Option<String> {
    let on = def.to_ascii_uppercase().find(" ON ")?;
    let open = on + def[on..].find('(')?;
    let mut depth = 0;
    let mut close = None;
    for (i, c) in def[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(open + i);
                    break;
                }
            }
            _ => {}
        }
    }
    let rest = def[close? + 1..].trim();
    let word = rest.get(..6).filter(|w| w.eq_ignore_ascii_case("WHERE "))?;
    let condition = rest[word.len()..].trim().trim_end_matches(';').trim();
    Some(unwrapped(condition).to_owned()).filter(|c| !c.is_empty())
}

/// `(x > 0)` as `x > 0`, when the brackets hold all of it.
pub(super) fn unwrapped(text: &str) -> &str {
    let Some(inner) = text.strip_prefix('(').and_then(|t| t.strip_suffix(')')) else { return text };
    let mut depth = 0;
    for c in inner.chars() {
        match c {
            '(' => depth += 1,
            ')' if depth == 0 => return text,
            ')' => depth -= 1,
            _ => {}
        }
    }
    if depth == 0 { inner } else { text }
}

pub(super) fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

// ---------- MySQL ----------

/// What a line of SHOW CREATE TABLE defines: a column, a key, a foreign key
/// or a check, by the name it starts with.
pub(super) fn mysql_line(line: &str, s: &Structure) -> Vec<Item> {
    let line = line.trim_start();
    let column = |name: &str| s.columns.iter().position(|c| c.name == name).map(Item::Column);
    let index = |name: &str| s.indexes.iter().position(|i| i.name == name).map(Item::Index);
    if line.starts_with('`') {
        let Some(name) = backticked(line) else { return Vec::new() };
        // MariaDB writes a column's own check at the end of its line. Where two columns' are the
        // same, each is named after its own.
        let written = line.strip_suffix(',').unwrap_or(line);
        let its = |k: &Check| k.in_column && written.ends_with(&format!(" CHECK ({})", k.expression));
        let named = s.checks.iter().position(|k| its(k) && k.name.as_deref() == Some(name.as_str()));
        let check = named.or_else(|| s.checks.iter().position(its));
        return column(&name).into_iter().chain(check.map(Item::Check)).collect();
    }
    let found = if line.starts_with("PRIMARY KEY") {
        index("PRIMARY")
    } else if let Some(rest) =
        ["UNIQUE KEY ", "KEY ", "FULLTEXT KEY ", "SPATIAL KEY "].iter().find_map(|k| line.strip_prefix(k))
    {
        backticked(rest).and_then(|name| index(&name))
    } else if let Some(rest) = line.strip_prefix("CONSTRAINT ") {
        let name = backticked(rest);
        let fk = s.foreign_keys.iter().position(|k| k.name == name).map(Item::ForeignKey);
        fk.or_else(|| s.checks.iter().position(|k| k.name == name).map(Item::Check))
    } else {
        None
    };
    found.into_iter().collect()
}

/// Whether MariaDB's SHOW CREATE TABLE has a check on a line of its own, as the table's. One that
/// isn't is its column's, whose line ends with it; it has the name the column was made with,
/// which RENAME COLUMN leaves it. The text is the same there as in the catalog, letter for letter.
pub(super) fn table_s_check(create: &str, name: &str, clause: &str) -> bool {
    let line = format!("CONSTRAINT {} CHECK ({clause})", Dialect::Mysql.quote(name));
    create.lines().any(|l| l.trim_start().strip_suffix(',').unwrap_or(l.trim_start()) == line)
}

/// What a check on a line of its own says there, as MySQL's all are. Its catalog has the text too,
/// but with a backslash before each quote, and letters like é as two others.
pub(super) fn check_as_made(create: &str, name: &str) -> Option<String> {
    let begins = format!("CONSTRAINT {} CHECK (", Dialect::Mysql.quote(name));
    let says = create.lines().find_map(|l| l.trim_start().strip_prefix(&begins))?;
    let says = says.strip_suffix(',').unwrap_or(says);
    let says = says.strip_suffix(" /*!80016 NOT ENFORCED */").unwrap_or(says);
    says.strip_suffix(')').map(str::to_owned)
}

/// The name at the start of `text`, written `like``this`.
fn backticked(text: &str) -> Option<String> {
    let mut chars = text.strip_prefix('`')?.chars().peekable();
    let mut name = String::new();
    while let Some(c) = chars.next() {
        if c == '`' {
            if chars.peek() == Some(&'`') {
                chars.next();
            } else {
                return Some(name);
            }
        }
        name.push(c);
    }
    None
}

/// 48 kB, 1.2 MB, as pg_size_pretty puts it.
pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["kB", "MB", "GB", "TB"];
    if bytes < 10 * 1024 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 10.0 * 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{} {}", value.round() as u64, UNITS[unit])
}

// ---------- SQLite ----------

/// Reads what SQLite's catalog doesn't keep from the CREATE TABLE as written:
/// its checks, the names given with CONSTRAINT, and comments after columns.
/// Returns what each line of `sql` defines.
pub(super) fn sqlite_table(sql: &str, s: &mut Structure) -> Vec<Vec<Item>> {
    let tokens = sql::tokens(sql, Dialect::Sqlite);
    let line_of = |at: usize| sql[..at].matches('\n').count();
    let mut lines = vec![Vec::new(); sql.matches('\n').count() + 1];
    let Some(open) = tokens.iter().position(|t| text(sql, t) == "(") else { return lines };

    // The definitions between the brackets, split at top-level commas.
    let mut segments: Vec<std::ops::Range<usize>> = Vec::new();
    let (mut depth, mut start) = (0, open + 1);
    for (i, t) in tokens.iter().enumerate().skip(open) {
        match text(sql, t) {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    segments.push(start..i);
                    break;
                }
            }
            "," if depth == 1 => {
                segments.push(start..i);
                start = i + 1;
            }
            _ => {}
        }
    }

    for (n, range) in segments.iter().enumerate() {
        let all = &tokens[range.clone()];
        let words: Vec<&Token> =
            all.iter().filter(|t| !matches!(t.kind, Kind::Space | Kind::Comment)).collect();
        let Some(first) = words.first() else { continue };
        let upper = |t: &Token| text(sql, t).to_ascii_uppercase();
        let constraint =
            ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"].contains(&upper(first).as_str());
        let mut defines = Vec::new();
        let column = if constraint {
            None
        } else {
            s.columns.iter().position(|c| c.name.eq_ignore_ascii_case(&unquote(text(sql, first))))
        };
        if let Some(c) = column {
            defines.push(Item::Column(c));
            // A comment after the definition, on its line: inside this segment
            // when it's the last, or just after the comma that ends it.
            let end = words.last().unwrap().range.end;
            let after_last = all.iter().filter(move |t| t.range.start >= end);
            let next = segments.get(n + 1).map(|r| &tokens[r.clone()]).unwrap_or(&[]);
            let leading = next.iter().take_while(|t| matches!(t.kind, Kind::Space | Kind::Comment));
            let line = line_of(words.last().unwrap().range.end);
            if let Some(comment) =
                after_last.chain(leading).find(|t| t.kind == Kind::Comment && line_of(t.range.start) == line)
            {
                s.columns[c].comment = Some(comment_text(text(sql, comment)));
            }
        }
        let name_of = |i: usize| words.get(i).map(|t| unquote(text(sql, t)));
        let mut constraint_name = None;
        let mut i = 0;
        while i < words.len() {
            match upper(words[i]).as_str() {
                "CONSTRAINT" => constraint_name = name_of(i + 1),
                "PRIMARY" => {
                    defines.extend(
                        s.indexes.iter().position(|x| x.kind == IndexKind::PrimaryKey).map(Item::Index),
                    );
                }
                "UNIQUE" => {
                    let cols = match column {
                        Some(c) => vec![s.columns[c].name.clone()],
                        None => bracketed(sql, &words[i + 1..]),
                    };
                    let found = s
                        .indexes
                        .iter()
                        .position(|x| x.kind == IndexKind::UniqueKey && same_names(&x.covers, &cols));
                    defines.extend(found.map(Item::Index));
                }
                "REFERENCES" | "FOREIGN" => {
                    let cols = match column {
                        Some(c) => vec![s.columns[c].name.clone()],
                        None => bracketed(sql, &words[i + 1..]),
                    };
                    if let Some(k) = s.foreign_keys.iter().position(|fk| same_names(&fk.columns, &cols)) {
                        if constraint_name.is_some() && s.foreign_keys[k].name.is_none() {
                            s.foreign_keys[k].name = constraint_name.clone();
                        }
                        if !defines.contains(&Item::ForeignKey(k)) {
                            defines.push(Item::ForeignKey(k));
                        }
                    }
                }
                "CHECK" if words.get(i + 1).is_some_and(|t| text(sql, t) == "(") => {
                    let open = words[i + 1].range.start;
                    let close = closing(sql, &tokens, open);
                    defines.push(Item::Check(s.checks.len()));
                    s.checks.push(Check {
                        name: constraint_name.take(),
                        expression: sql[open + 1..close].trim().to_owned(),
                        column: column.map(|c| s.columns[c].name.clone()),
                        in_column: false,
                    });
                }
                _ => {}
            }
            i += 1;
        }
        let (from, to) = (line_of(first.range.start), line_of(words.last().unwrap().range.end));
        for line in &mut lines[from..=to] {
            for item in &defines {
                if !line.contains(item) {
                    line.push(*item);
                }
            }
        }
    }
    lines
}

/// When, on what and what a SQLite trigger does, from its CREATE TRIGGER.
pub(super) fn sqlite_trigger(name: &str, sql: &str, columns: &[ColumnDef]) -> Trigger {
    let tokens = sql::tokens(sql, Dialect::Sqlite);
    let words: Vec<&Token> =
        tokens.iter().filter(|t| !matches!(t.kind, Kind::Space | Kind::Comment)).collect();
    let upper = |t: &&Token| text(sql, t).to_ascii_uppercase();
    let mut i = words.iter().position(|t| upper(t) == "TRIGGER").map_or(0, |i| i + 1);
    if words.get(i).is_some_and(|t| upper(t) == "IF") {
        i += 3;
    }
    i = (i + 1).min(words.len()); // past the name
    let timing = match words.get(i).map(upper).as_deref() {
        Some("BEFORE") => {
            i += 1;
            "BEFORE"
        }
        Some("AFTER") => {
            i += 1;
            "AFTER"
        }
        Some("INSTEAD") => {
            i = (i + 2).min(words.len());
            "INSTEAD OF"
        }
        _ => "BEFORE",
    };
    let on = words[i..].iter().position(|t| upper(t) == "ON").map_or(words.len(), |n| i + n);
    let events =
        words[i.min(on)..on].iter().map(|t| text(sql, t)).collect::<Vec<_>>().join(" ").replace(" ,", ",");
    let body = words
        .iter()
        .position(|t| upper(t) == "BEGIN")
        .map(|b| {
            let end = words.iter().rposition(|t| upper(t) == "END").unwrap_or(words.len() - 1);
            let (from, to) = (words[b].range.end, words[end].range.start);
            if from < to { &sql[from..to] } else { "" }
        })
        .unwrap_or("");
    Trigger {
        name: name.to_owned(),
        timing: timing.to_owned(),
        events,
        each_row: true,
        action: one_line(body),
        function: None,
        enabled: true,
        definition: sql.trim_end().trim_end_matches(';').to_owned(),
        uses: names_used(sql, Dialect::Sqlite, columns),
    }
}

/// The table's columns that `sql` names, in the table's order. A rough reading,
/// by name alone, for warnings: PostgreSQL's dollar-quoted bodies are read too.
pub(crate) fn names_used(sql: &str, d: Dialect, columns: &[ColumnDef]) -> Vec<String> {
    let mut found = Vec::new();
    collect_names(sql, d, &mut found);
    columns
        .iter()
        .filter(|c| found.iter().any(|n| n.eq_ignore_ascii_case(&c.name)))
        .map(|c| c.name.clone())
        .collect()
}

fn collect_names(sql: &str, d: Dialect, found: &mut Vec<String>) {
    for t in sql::tokens(sql, d) {
        let word = text(sql, &t);
        match t.kind {
            Kind::Word | Kind::Keyword | Kind::Quoted => found.push(unquote(word)),
            Kind::Str if word.starts_with('$') => {
                let tag_end = word[1..].find('$').map_or(1, |i| i + 2);
                let inner = &word[tag_end..word.len().saturating_sub(tag_end).max(tag_end)];
                collect_names(inner, d, found);
            }
            _ => {}
        }
    }
}

/// Whether `sql` names the table `name` (SQLite, where views keep only their text).
pub(super) fn names_table(sql: &str, name: &str) -> bool {
    sql::tokens(sql, Dialect::Sqlite).iter().any(|t| {
        matches!(t.kind, Kind::Word | Kind::Quoted | Kind::Keyword)
            && unquote(text(sql, t)).eq_ignore_ascii_case(name)
    })
}

fn text<'a>(sql: &'a str, t: &Token) -> &'a str {
    &sql[t.range.clone()]
}

/// A name without the quotes it was written in.
fn unquote(name: &str) -> String {
    let inner = match name.as_bytes().first() {
        Some(b'"' | b'`') => &name[1..name.len().saturating_sub(1).max(1)],
        Some(b'[') => name.trim_start_matches('[').trim_end_matches(']'),
        _ => return name.to_owned(),
    };
    inner.replace("\"\"", "\"").replace("``", "`")
}

/// The names in the brackets at the start of `words`: `(a, b)`.
fn bracketed(sql: &str, words: &[&Token]) -> Vec<String> {
    let Some(open) = words.iter().position(|t| text(sql, t) == "(") else { return Vec::new() };
    words[open + 1..]
        .iter()
        .take_while(|t| text(sql, t) != ")")
        .filter(|t| matches!(t.kind, Kind::Word | Kind::Quoted | Kind::Keyword))
        .map(|t| unquote(text(sql, t)))
        .collect()
}

/// Where the bracket opened at byte `open` closes.
fn closing(sql: &str, tokens: &[Token], open: usize) -> usize {
    let mut depth = 0;
    for t in tokens.iter().filter(|t| t.range.start >= open) {
        match text(sql, t) {
            "(" => depth += 1,
            ")" => {
                depth -= 1;
                if depth == 0 {
                    return t.range.start;
                }
            }
            _ => {}
        }
    }
    sql.len()
}

fn same_names(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

fn comment_text(comment: &str) -> String {
    let inner = comment.strip_prefix("--").unwrap_or(comment);
    let inner = inner.strip_prefix("/*").and_then(|c| c.strip_suffix("*/")).unwrap_or(inner);
    inner.trim().to_owned()
}

/// A body on one line, spaces squeezed.
pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One reference per key: a key over several columns comes a row per column.
pub(super) fn group_references(rows: impl Iterator<Item = Reference>) -> Vec<Reference> {
    let mut out: Vec<Reference> = Vec::new();
    for r in rows {
        match out.last_mut() {
            Some(last) if last.name == r.name && last.table == r.table => {
                last.columns.extend(r.columns);
                last.refers_to.extend(r.refers_to);
            }
            _ => out.push(r),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Pools;
    use sqlx::AssertSqlSafe;
    use sqlx::sqlite::SqlitePoolOptions;

    const SCHEMA: &str = "
        CREATE TABLE plans (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE,
            monthly_price NUMERIC NOT NULL CHECK (monthly_price > 0));
        CREATE TABLE customers (
            id INTEGER PRIMARY KEY,
            email TEXT NOT NULL UNIQUE,
            name TEXT NOT NULL,
            plan TEXT NOT NULL REFERENCES plans(name) ON UPDATE CASCADE,
            signed_up DATE NOT NULL DEFAULT (date('now')),
            mrr NUMERIC NOT NULL DEFAULT 0 CHECK (mrr >= 0),
            notes TEXT, -- internal; never shown to the customer
            CONSTRAINT one_plan_each UNIQUE (email, plan)
        );
        CREATE INDEX customers_signed_up_idx ON customers (signed_up DESC);
        CREATE TRIGGER customers_name_trim AFTER INSERT ON customers
        BEGIN
            UPDATE customers SET name = trim(NEW.name) WHERE id = NEW.id;
        END;
        CREATE VIEW scale_customers AS SELECT id, email, mrr FROM customers WHERE plan = 'scale';";

    async fn sample() -> Session {
        let pool = SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(AssertSqlSafe(SCHEMA)).execute(&pool).await.unwrap();
        Session::from(Pools::Sqlite(pool))
    }

    fn table(name: &str, is_view: bool) -> TableRef {
        TableRef { schema: None, name: name.into(), is_view }
    }

    #[tokio::test]
    async fn sqlite_lists_what_its_catalog_keeps_and_reads_the_rest_from_the_sql() {
        let session = sample().await;
        let s = structure(&session, &table("customers", false)).await.unwrap();
        let names: Vec<&str> = s.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["id", "email", "name", "plan", "signed_up", "mrr", "notes"]);
        assert_eq!(s.columns[4].default.as_deref(), Some("date('now')"));
        assert!(!s.columns[1].nullable && s.columns[6].nullable);
        assert!(s.columns[0].primary_key && !s.columns[1].primary_key);
        // sqlx asks for foreign keys unless told not to.
        assert_eq!(s.foreign_keys_enforced, Some(true));
        assert_eq!(s.columns[6].comment.as_deref(), Some("internal; never shown to the customer"));

        // The rowid key has no index; the UNIQUEs have SQLite's own.
        let kinds: Vec<(&str, &str, IndexKind)> =
            s.indexes.iter().map(|i| (i.name.as_str(), i.columns.as_str(), i.kind)).collect();
        assert_eq!(
            kinds,
            [
                ("customers_signed_up_idx", "signed_up DESC", IndexKind::Index),
                ("sqlite_autoindex_customers_1", "email", IndexKind::UniqueKey),
                ("sqlite_autoindex_customers_2", "email, plan", IndexKind::UniqueKey),
            ]
        );
        let fk = &s.foreign_keys[0];
        assert_eq!((fk.columns.clone(), fk.target_label.as_str()), (vec!["plan".to_owned()], "plans"));
        assert_eq!((fk.target_columns.clone(), fk.on_update.as_str()), (vec!["name".to_owned()], "CASCADE"));
        assert_eq!(s.checks.len(), 1);
        assert_eq!(
            (s.checks[0].expression.as_str(), s.checks[0].column.as_deref()),
            ("mrr >= 0", Some("mrr"))
        );

        let t = &s.triggers[0];
        assert_eq!(
            (t.name.as_str(), t.timing.as_str(), t.events.as_str()),
            ("customers_name_trim", "AFTER", "INSERT")
        );
        assert_eq!(t.action, "UPDATE customers SET name = trim(NEW.name) WHERE id = NEW.id;");
        assert_eq!(s.source, "as written, from sqlite_schema");
    }

    #[tokio::test]
    async fn sqlite_ddl_lines_know_what_they_define() {
        let session = sample().await;
        let s = structure(&session, &table("customers", false)).await.unwrap();
        let lines: Vec<&str> = s.ddl.lines().collect();
        assert_eq!(lines.len(), s.lines.len());
        let line = |item| s.lines_of(item).map(|i| lines[i].trim()).collect::<Vec<_>>();
        assert_eq!(line(Item::Column(1)), ["email TEXT NOT NULL UNIQUE,"]);
        assert_eq!(line(Item::Index(1)), ["email TEXT NOT NULL UNIQUE,"]);
        assert_eq!(line(Item::Index(2)), ["CONSTRAINT one_plan_each UNIQUE (email, plan)"]);
        assert_eq!(
            line(Item::Index(0)),
            ["CREATE INDEX customers_signed_up_idx ON customers (signed_up DESC);"]
        );
        assert_eq!(
            line(Item::ForeignKey(0)),
            ["plan TEXT NOT NULL REFERENCES plans(name) ON UPDATE CASCADE,"]
        );
        assert_eq!(line(Item::Check(0)), ["mrr NUMERIC NOT NULL DEFAULT 0 CHECK (mrr >= 0),"]);
        assert_eq!(
            line(Item::Trigger(0)).first(),
            Some(&"CREATE TRIGGER customers_name_trim AFTER INSERT ON customers")
        );
        assert_eq!(line(Item::Trigger(0)).last(), Some(&"END;"));
        assert!(lines[0].starts_with("CREATE TABLE customers ("));
        assert!(s.ddl.contains(");\nCREATE INDEX"), "{}", s.ddl);
    }

    #[tokio::test]
    async fn sqlite_keys_point_both_ways_and_views_show_their_definition() {
        let session = sample().await;
        let plans = structure(&session, &table("plans", false)).await.unwrap();
        let r = &plans.referenced_by[0];
        assert_eq!((r.label.as_str(), r.columns.clone()), ("customers", vec!["plan".to_owned()]));
        assert_eq!((r.refers_to.clone(), r.on_delete.as_str()), (vec!["name".to_owned()], "NO ACTION"));
        assert_eq!(plans.checks[0].expression, "monthly_price > 0");
        // Two definitions on one line: that line defines both.
        assert!(plans.lines[0].contains(&Item::Column(0)) && plans.lines[0].contains(&Item::Column(1)));
        assert_eq!(plans.lines[1], [Item::Column(2), Item::Check(0)]);

        let view = structure(&session, &table("scale_customers", true)).await.unwrap();
        assert_eq!(view.columns.len(), 3);
        assert!(view.indexes.is_empty() && view.foreign_keys.is_empty());
        assert!(view.ddl.starts_with("CREATE VIEW scale_customers AS SELECT"), "{}", view.ddl);
    }

    #[test]
    fn mysql_lines_are_matched_by_the_names_they_start_with() {
        let columns = ["id", "e`mail"]
            .iter()
            .map(|n| ColumnDef {
                name: (*n).into(),
                type_name: "int".into(),
                nullable: false,
                primary_key: false,
                default: None,
                automatic: None,
                comment: None,
            })
            .collect();
        let mut s = Structure { columns, ..Default::default() };
        for name in ["PRIMARY", "customers_email_key"] {
            s.indexes.push(Index {
                name: name.into(),
                columns: String::new(),
                covers: Vec::new(),
                unique: true,
                kind: IndexKind::Index,
                method: None,
                definition: None,
                condition: None,
            });
        }
        s.checks.push(Check {
            name: Some("mrr_check".into()),
            expression: String::new(),
            column: None,
            in_column: false,
        });
        assert_eq!(mysql_line("  `e``mail` varchar(255) NOT NULL,", &s), [Item::Column(1)]);
        assert_eq!(mysql_line("  PRIMARY KEY (`id`),", &s), [Item::Index(0)]);
        assert_eq!(mysql_line("  UNIQUE KEY `customers_email_key` (`email`),", &s), [Item::Index(1)]);
        assert_eq!(mysql_line("  CONSTRAINT `mrr_check` CHECK ((`mrr` >= 0))", &s), [Item::Check(0)]);
        assert!(mysql_line(") ENGINE=InnoDB DEFAULT CHARSET=utf8mb4", &s).is_empty());
    }

    #[test]
    fn a_check_says_what_show_create_table_has() {
        let create = "CREATE TABLE `t` (\n  \
            `a` varchar(20) DEFAULT NULL COMMENT 'CONSTRAINT `a` CHECK (no)',\n  \
            CONSTRAINT `a` CHECK ((`a` in (_utf8mb4'là',_utf8mb4'it\\'s'))),\n  \
            CONSTRAINT `b``x` CHECK (json_valid(`a`)) /*!80016 NOT ENFORCED */,\n  \
            CONSTRAINT `last` CHECK ((`z` > 0))\n\
            ) ENGINE=InnoDB";
        let says = |name: &str| check_as_made(create, name);
        assert_eq!(says("a").as_deref(), Some("(`a` in (_utf8mb4'là',_utf8mb4'it\\'s'))"));
        assert_eq!(says("b`x").as_deref(), Some("json_valid(`a`)"));
        assert_eq!(says("last").as_deref(), Some("(`z` > 0)"));
        assert_eq!(says("gone"), None);
    }

    /// By MariaDB's SHOW CREATE TABLE, which is so on every version.
    #[test]
    fn a_column_s_own_check_is_told_from_the_table_s() {
        let create = "CREATE TABLE `t` (\n  \
            `a` varchar(20) DEFAULT 'x' COMMENT 'CONSTRAINT `a` CHECK (`a` > 0)' CHECK (`a` <> 'é\\'s'),\n  \
            `z` int(11) DEFAULT NULL CHECK (`z` > 0),\n  \
            `y` int(11) DEFAULT NULL CHECK (`z` > 0),\n  \
            PRIMARY KEY (`id`),\n  \
            CONSTRAINT `a` CHECK (`a` <> 'zz'),\n  \
            CONSTRAINT `b``x` CHECK (`a` in ('one','two') or octet_length(`a`) > 3),\n  \
            CONSTRAINT `last` CHECK (`z` > 0)\n\
            ) ENGINE=InnoDB";
        let table_s = |name: &str, clause: &str| table_s_check(create, name, clause);
        assert!(table_s("a", "`a` <> 'zz'"));
        assert!(table_s("b`x", "`a` in ('one','two') or octet_length(`a`) > 3"));
        assert!(table_s("last", "`z` > 0"));
        assert!(!table_s("a", "`a` <> 'é\\'s'"));
        assert!(!table_s("a", "`a` > 0"), "only a comment says so");
        assert!(!table_s("was", "`z` > 0"), "named as its column was");

        // And each is on the line that has it, whatever its column is called now.
        let check = |name: &str, expression: &str, in_column: bool| Check {
            name: Some(name.into()),
            expression: expression.into(),
            column: None,
            in_column,
        };
        let s = Structure {
            checks: vec![
                check("was", "`z` > 0", true),
                check("y", "`z` > 0", true),
                check("last", "`z` > 0", false),
            ],
            ..Default::default()
        };
        let on = |i: usize| mysql_line(create.lines().nth(i).unwrap(), &s);
        assert_eq!(on(1), []);
        assert_eq!(on(2), [Item::Check(0)]);
        assert_eq!(on(3), [Item::Check(1)]);
        assert_eq!(on(7), [Item::Check(2)]);
    }

    #[test]
    fn mysql_views_name_the_columns_they_use_in_the_sql_mysql_keeps() {
        let columns: Vec<ColumnDef> = ["id", "email", "mrr", "country"]
            .iter()
            .map(|n| ColumnDef {
                name: (*n).into(),
                type_name: "int".into(),
                nullable: false,
                primary_key: false,
                default: None,
                automatic: None,
                comment: None,
            })
            .collect();
        // How MySQL 8.4 keeps `SELECT id, mrr * 12 AS yearly FROM customers WHERE country = 'US'`.
        let sql = "select `shop`.`customers`.`id` AS `id`,(`shop`.`customers`.`mrr` * 12) AS `yearly` \
                   from `shop`.`customers` where (`shop`.`customers`.`country` = 'US')";
        assert_eq!(names_used(sql, Dialect::Mysql, &columns), ["id", "mrr", "country"]);
    }

    #[test]
    fn postgres_index_columns_and_trigger_kinds_are_read() {
        let def =
            "CREATE UNIQUE INDEX i ON public.t USING btree (lower(email), signed_up DESC) WHERE (x > 0)";
        assert_eq!(index_columns(def).as_deref(), Some("lower(email), signed_up DESC"));
        assert_eq!(index_condition(def).as_deref(), Some("x > 0"));
        // SQLite keeps it as written; brackets that don't hold all of it stay.
        let def = "CREATE INDEX live ON customers (country) WHERE country IS NOT NULL";
        assert_eq!(index_condition(def).as_deref(), Some("country IS NOT NULL"));
        let def = "CREATE INDEX i ON t (a) WHERE (a > 0) AND (b < 1)";
        assert_eq!(index_condition(def).as_deref(), Some("(a > 0) AND (b < 1)"));
        assert_eq!(index_condition("CREATE INDEX i ON public.t USING btree (a)"), None);
        // BEFORE, row, INSERT and UPDATE OF name.
        let (timing, events) = pg_trigger_kind(1 | 2 | 4 | 16, &["name".into()]);
        assert_eq!((timing.as_str(), events.as_str()), ("BEFORE", "INSERT, UPDATE OF name"));
        assert_eq!(pg_trigger_kind(64 | 8, &[]).0, "INSTEAD OF");
        assert_eq!([size(2048), size(320 * 1024), size(48 * 1024 * 1024)], ["2048 bytes", "320 kB", "48 MB"]);
    }
}
