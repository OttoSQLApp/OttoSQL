//! Changes to a ClickHouse table, and a new one (reports/ClickHouse.md, "Changing tables"; the
//! picks are in design/clickhouse-tables.html). All of it tried on 26.3 and 26.12 (30 Dec 2026).
//!
//! - **One `ALTER TABLE` makes them all,** or none if the server refuses one. A column is changed
//!   once in it: of two changes to the same one, the second is refused, or on 26.3 left out
//!   without a word. So a default is taken off in a statement of its own, before a new type or
//!   after it.
//! - **It answers before it's done.** What a table is changes at once; its rows are rewritten a
//!   piece at a time after that: for a new type, a default written into them, an index built on
//!   them. The commit follows that work ([`Work`]), and undoes what's stopped part-way.
//! - **A rename or a delete is never stopped.** Cancelled part-way, the renamed column reads as 0
//!   in the pieces that weren't reached. So where the commit also has work that takes a while,
//!   those go in a statement of their own, first, which is over in a moment.
//! - **NULL is part of a type:** `Nullable(String)`.
//! - **A table's sorting is for good,** and so are the columns it's by.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::{Alter, Badge, Change, ColumnRef, Finding, Level, Mark, NewColumn, NewIndex, Plan, Probe};
use super::{Step, Trouble, apply_edits, check_id, plural, significant, thousands};
use crate::db::browse::{Dialect, TableRef};
use crate::db::dialect::unwrapped;
use crate::db::structure::{Check, ColumnDef, Hold, Index, Item, Structure};
use crate::editor::sql::{self, Kind, Token};

const D: Dialect = Dialect::Clickhouse;

// ---------- Types ----------

/// Whether a value of the type can be missing.
pub fn nullable(type_name: &str) -> bool {
    let inner = type_name.trim();
    let inner = inner.strip_prefix("LowCardinality(").unwrap_or(inner);
    ["Nullable(", "Variant(", "Dynamic"].iter().any(|t| inner.starts_with(t))
}

/// The type with NULL allowed in it, or not. Nothing where it can't be told either way: a
/// `Dynamic` always takes one.
pub fn with_null(type_name: &str, allows: bool) -> Option<String> {
    let t = type_name.trim();
    if nullable(t) == allows {
        return Some(t.to_owned());
    }
    let inside =
        |t: &str, name: &str| Some(t.strip_prefix(name)?.strip_prefix('(')?.strip_suffix(')')?.to_owned());
    match (inside(t, "LowCardinality"), allows) {
        (Some(inner), true) => Some(format!("LowCardinality(Nullable({inner}))")),
        (Some(inner), false) => Some(format!("LowCardinality({})", inside(&inner, "Nullable")?)),
        (None, true) => Some(format!("Nullable({t})")),
        (None, false) => inside(t, "Nullable"),
    }
}

/// The type a column has once the changes are made.
pub fn type_now(a: &Alter, c: &ColumnDef) -> String {
    let t = a.retyped.get(&c.name).unwrap_or(&c.type_name);
    match a.nullable.get(&c.name) {
        Some(allows) => with_null(t, *allows).unwrap_or_else(|| t.clone()),
        None => t.clone(),
    }
}

/// A type's name without what's in its brackets: `Decimal`.
fn base(type_name: &str) -> &str {
    let t = unwrapped(type_name);
    t.split(['(', ' ']).next().unwrap_or(t)
}

/// Why no column can be of this type, for one that would allow NULL.
fn cant_be_null(type_name: &str) -> Option<String> {
    let t = type_name.trim();
    let inner = t.strip_prefix("Nullable(")?.strip_suffix(')')?;
    // Tuples can from 26.12 on, and not before: that's left to the server.
    let never = ["Array(", "Map(", "Nested(", "Nullable(", "LowCardinality(", "AggregateFunction("];
    never
        .iter()
        .any(|n| inner.starts_with(n))
        .then(|| format!("ClickHouse has no {t}: {inner} takes no NULL."))
}

/// Whether NULL can be allowed in a column of this type, or not allowed any more.
pub fn null_can_change(type_name: &str) -> bool {
    with_null(type_name, !nullable(type_name)).is_some_and(|to| cant_be_null(&to).is_none())
}

/// What a value starts at in a column of the type, as SQL: what a NULL is made, where there's one
/// after all.
fn starts_at(type_name: &str) -> String {
    match base(type_name) {
        "String" | "FixedString" => "''".to_owned(),
        t if is_number(t) => "0".to_owned(),
        _ => format!("defaultValueOfTypeName({})", D.text_literal(type_name)),
    }
}

fn is_number(base: &str) -> bool {
    let whole = base.trim_start_matches('U').strip_prefix("Int");
    whole.is_some_and(|bits| bits.parse::<u16>().is_ok())
        || base.starts_with("Float")
        || base.starts_with("BFloat")
        || base.starts_with("Decimal")
}

fn is_time(base: &str) -> bool {
    matches!(base, "Date" | "Date32" | "DateTime" | "DateTime64")
}

/// What a table can't be sorted by, whatever it holds.
fn unsortable(type_name: &str) -> bool {
    let t = type_name.trim();
    let never = ["JSON", "Variant(", "Dynamic", "AggregateFunction(", "SimpleAggregateFunction(", "Object("];
    never.iter().any(|n| t.starts_with(n))
}

// ---------- Names in SQL ----------

fn parts(text: &str) -> Vec<Token> {
    sql::tokens(text, D).into_iter().filter(significant).collect()
}

fn is_name(t: &Token) -> bool {
    matches!(t.kind, Kind::Word | Kind::Keyword | Kind::Quoted)
}

/// A name as it's written, without its quotes.
fn named(text: &str) -> String {
    match text.chars().next() {
        Some('`' | '"') => crate::db::clickhouse_driver::unquoted(text),
        _ => text.to_owned(),
    }
}

/// Whether an expression of the table's own names the column.
pub fn names(expression: &str, column: &str) -> bool {
    let all = parts(expression);
    let text = |i: usize| all.get(i).map(|t| &expression[t.range.clone()]);
    (0..all.len()).any(|i| {
        let whole = match (text(i + 1), text(i + 2)) {
            // `n.a`, one of a Nested column's.
            (Some("."), Some(after)) => Some(format!("{}.{}", named(text(i).unwrap_or("")), named(after))),
            _ => None,
        };
        is_name(&all[i])
            && text(i + 1) != Some("(")
            && (named(text(i).unwrap_or("")) == column || whole.as_deref() == Some(column))
    })
}

/// The expression with its columns' new names. A column's name is the same only in the same case.
fn renamed(expression: &str, renames: &BTreeMap<String, String>) -> String {
    let all = parts(expression);
    let text = |i: usize| all.get(i).map(|t| &expression[t.range.clone()]);
    let mut edits = Vec::new();
    for (i, token) in all.iter().enumerate().filter(|(_, t)| is_name(t)) {
        let after_dot = i > 0 && text(i - 1) == Some(".");
        let was = &expression[token.range.clone()];
        if let Some(to) = renames.get(&named(was)).filter(|_| !after_dot && text(i + 1) != Some("(")) {
            edits.push((token.range.clone(), D.quote(to)));
        }
    }
    apply_edits(expression, edits)
}

// ---------- Views that read a table ----------

/// The columns of a table that a view's query uses, of those it has, and whether it takes them all
/// with `*`. `query` is as `system.tables` has it: tables with their database, columns as written.
pub fn reads(query: &str, database: &str, table: &str, columns: &[String]) -> (Vec<String>, bool) {
    let all = parts(query);
    let text = |i: usize| all.get(i).map_or("", |t| &query[t.range.clone()]);
    let word = |i: usize, w: &str| text(i).eq_ignore_ascii_case(w);
    // What each table goes by in it: ours, and the others.
    let (mut ours, mut others) = (BTreeSet::new(), BTreeSet::new());
    let mut tables: BTreeSet<usize> = BTreeSet::new();
    for i in (0..all.len()).filter(|i| word(*i, "FROM") || word(*i, "JOIN")) {
        if !(all.get(i + 1).is_some_and(is_name) && text(i + 2) == "." && all.get(i + 3).is_some_and(is_name))
        {
            continue;
        }
        let (db, name) = (named(text(i + 1)), named(text(i + 3)));
        let its = if db == database && name == table { &mut ours } else { &mut others };
        its.insert(name);
        tables.extend(i + 1..=i + 3);
        if word(i + 4, "AS") {
            its.insert(named(text(i + 5)));
            tables.insert(i + 5);
        }
    }
    let star = (1..all.len()).any(|i| {
        text(i) == "*"
            && (word(i - 1, "SELECT") || word(i - 1, "DISTINCT") || matches!(text(i - 1), "," | "."))
    });
    let mut aliases = BTreeSet::new();
    let mut uses = BTreeSet::new();
    for (i, token) in all.iter().enumerate().filter(|(i, t)| is_name(t) && !tables.contains(i)) {
        let name = named(&query[token.range.clone()]);
        if i > 0 && word(i - 1, "AS") {
            // From here on it's this, and not the column.
            aliases.insert(name);
            continue;
        }
        if text(i + 1) == "(" || aliases.contains(&name) {
            continue;
        }
        let by = (i > 1 && text(i - 1) == ".").then(|| named(text(i - 2)));
        if by.is_none_or(|by| ours.contains(&by) || !others.contains(&by)) {
            uses.insert(name);
        }
    }
    let used = columns.iter().filter(|c| star || uses.contains(*c)).cloned().collect();
    (used, star)
}

/// Whether a view's query reads the table at all.
pub fn reads_table(query: &str, database: &str, table: &str) -> bool {
    let all = parts(query);
    let text = |i: usize| all.get(i).map_or("", |t| &query[t.range.clone()]);
    (0..all.len()).any(|i| text(i + 1) == "." && named(text(i)) == database && named(text(i + 2)) == table)
}

/// A view's query with the table under its new name. What names a column by the table's old one
/// goes on doing so: the table's called that there.
pub fn reading_from(query: &str, database: &str, from: &str, to: &str) -> String {
    let all = parts(query);
    let text = |i: usize| all.get(i).map_or("", |t| &query[t.range.clone()]);
    let table = |i: usize| text(i + 1) == "." && named(text(i)) == database && named(text(i + 2)) == from;
    let ends: Vec<usize> = (0..all.len()).filter(|i| table(*i)).map(|i| i + 2).collect();
    let by_name = (0..all.len())
        .any(|i| text(i + 1) == "." && named(text(i)) == from && (i == 0 || text(i - 1) != "."));
    let edits = ends.into_iter().map(|i| {
        let called = text(i + 1).eq_ignore_ascii_case("AS") || text(i + 1) == ".";
        let alias = if by_name && !called { format!(" AS {}", D.quote(from)) } else { String::new() };
        (all[i].range.clone(), format!("{}{alias}", D.quote(to)))
    });
    apply_edits(query, edits.collect())
}

/// The table that a name, quoted and with its database, is of: a view's, to delete it.
pub fn view_of(name: &str) -> TableRef {
    let all = parts(name);
    let text = |i: usize| all.get(i).map(|t| named(&name[t.range.clone()]));
    match (text(0), text(2)) {
        (Some(database), Some(view)) => TableRef { schema: Some(database), name: view, is_view: true },
        (one, _) => TableRef { schema: None, name: one.unwrap_or_default(), is_view: true },
    }
}

// ---------- What a new table keeps ----------

/// How a new table keeps its rows. It's for good.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Keeps {
    pub engine: Engine,
    /// The columns its rows are sorted by, first to last.
    pub sorted: Vec<u64>,
    pub split: Option<(Span, u64)>,
}

/// What becomes of rows that sort the same.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Engine {
    #[default]
    Plain,
    Replacing,
    Summing,
}

impl Engine {
    pub const ALL: [Engine; 3] = [Engine::Plain, Engine::Replacing, Engine::Summing];

    pub fn name(self) -> &'static str {
        match self {
            Engine::Plain => "MergeTree",
            Engine::Replacing => "ReplacingMergeTree",
            Engine::Summing => "SummingMergeTree",
        }
    }

    /// Beside its name, where it's picked.
    pub fn does(self) -> &'static str {
        match self {
            Engine::Plain => "keeps every row",
            Engine::Replacing => "keeps the last of the rows that sort the same",
            Engine::Summing => "adds up the rows that sort the same",
        }
    }

    /// Once it's picked, with what the table is sorted by.
    pub fn about(self, sorted: &[String]) -> String {
        let same = list(sorted);
        match self {
            Engine::Plain => "Keeps every row, as it came in.".to_owned(),
            // Tried on both: five rows in a table with nothing to sort by were soon one.
            Engine::Replacing if sorted.is_empty() => {
                "With nothing under Sorted by, all rows are the same to it: it keeps the last one, and no other."
                    .to_owned()
            }
            Engine::Summing if sorted.is_empty() => {
                "With nothing under Sorted by, all rows are the same to it: they become one.".to_owned()
            }
            Engine::Replacing => format!(
                "Of the rows with the same {same}, it keeps the last. The server does that when it tidies up, \
                 so for a while you may see both."
            ),
            Engine::Summing => format!(
                "Rows with the same {same} become one, with every other number added up, ids too. The server \
                 does that when it tidies up."
            ),
        }
    }
}

/// What a table is split by: a part of a date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Span {
    Month,
    Day,
}

impl Span {
    pub const ALL: [Span; 2] = [Span::Month, Span::Day];

    pub fn name(self) -> &'static str {
        match self {
            Span::Month => "month",
            Span::Day => "day",
        }
    }

    fn of(self, column: &str) -> String {
        match self {
            Span::Month => format!("toYYYYMM({column})"),
            Span::Day => format!("toYYYYMMDD({column})"),
        }
    }
}

/// Whether a table can be split by a part of it.
pub fn is_date(type_name: &str) -> bool {
    is_time(base(type_name)) && !nullable(type_name)
}

/// Whether a table can be sorted by a column of this type.
pub fn sorts(type_name: &str) -> bool {
    !nullable(type_name) && !unsortable(type_name)
}

/// What a new table's first column has for its default: numbers that rise with time, and that no
/// two servers give twice. No column counts by itself.
pub const NUMBERS: &str = "generateSnowflakeID()";

// ---------- Kinds of index ----------

/// A kind of index, as it's picked (3A in the mockup).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IndexKind {
    pub name: &'static str,
    /// What the server calls it.
    pub method: &'static str,
    pub about: &'static str,
}

/// Those offered. What each is good for was measured on ten million rows; reports/ClickHouse.md
/// has the table.
pub const INDEXES: [IndexKind; 4] = [
    IndexKind {
        name: "Smallest and largest",
        method: "minmax",
        about: "For dates and numbers that rise along with the rows. No help if they're spread evenly over the \
                table.",
    },
    IndexKind {
        name: "A few values",
        method: "set(100)",
        about: "For a column with few different values. No help if they're spread evenly over the table.",
    },
    IndexKind {
        name: "One exact value",
        method: "bloom_filter",
        about: "For finding one value among very many. No help with part of a text.",
    },
    IndexKind {
        name: "Part of a text",
        method: "text(tokenizer = ngrams(3))",
        about: "For finding a few letters anywhere in a text. Takes the most disk space.",
    },
];

/// The one that `method` is, however it's spaced.
pub fn index_kind(method: &str) -> Option<&'static IndexKind> {
    let plain = |m: &str| m.chars().filter(|c| !c.is_whitespace()).collect::<String>().to_lowercase();
    INDEXES.iter().find(|k| plain(k.method) == plain(method))
}

/// Whether an index of this kind can be on a column of this type, and is of use there: the
/// smallest and the largest of texts that come in any order say nothing.
pub fn suits(kind: &IndexKind, type_name: &str) -> bool {
    let words = matches!(base(type_name), "String" | "FixedString" | "UUID" | "Bool");
    !cant_index(kind.method, type_name) && !(kind.method == "minmax" && words)
}

/// What a search looks like that an index of this kind can help, for the column it's on.
pub fn searches(method: &str, column: &str, type_name: &str) -> String {
    let base = base(type_name);
    let one = match base {
        "String" | "FixedString" => "'KE'".to_owned(),
        b if is_time(b) => "'2026-12-30'".to_owned(),
        b if b.starts_with("Enum") => "'new'".to_owned(),
        "Bool" => "true".to_owned(),
        "UUID" => "'61f0c404-…'".to_owned(),
        _ => "42".to_owned(),
    };
    let how = match index_kind(method).map(|k| k.method) {
        Some("minmax") if !matches!(base, "String" | "FixedString" | "UUID" | "Bool") => {
            format!("{column} >= {one}")
        }
        Some("text(tokenizer = ngrams(3))") => format!("{column} LIKE '%nai%'"),
        _ => format!("{column} = {one}"),
    };
    format!("Can speed up searches such as {how}.")
}

/// Why a kind of index can't be on a column of this type.
fn cant_index(method: &str, type_name: &str) -> bool {
    let base = base(type_name);
    match method.split('(').next().unwrap_or("") {
        "bloom_filter" => {
            base.starts_with("Decimal") || matches!(base, "Map" | "JSON" | "Dynamic" | "Variant")
        }
        "text" | "ngrambf_v1" | "tokenbf_v1" => !matches!(base, "String" | "FixedString" | "Array" | "Map"),
        _ => matches!(base, "JSON" | "Dynamic" | "Variant"),
    }
}

// ---------- A statement that makes several changes ----------

/// What one `ALTER TABLE` makes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Several {
    pub makes: Vec<Made>,
    /// What goes on once the server has answered.
    pub works: Vec<Work>,
    /// Columns that have a name for the time being, until the next statement gives them theirs:
    /// two that swap names.
    pub aside: Vec<(String, String)>,
    /// Columns with a default for the time being, which another statement takes off.
    pub lent: Vec<String>,
}

/// One change, in words.
#[derive(Clone, Debug, PartialEq)]
pub struct Made {
    pub badge: Badge,
    /// Each with whether it's what's new.
    pub words: Vec<(String, bool)>,
    pub change: Change,
}

/// Rewriting a table's rows, which goes on after the server has answered.
#[derive(Clone, Debug, PartialEq)]
pub struct Work {
    pub on: On,
    /// The column or the index, by the name the statement has it by.
    pub name: String,
    /// The changes that aren't made until it's done: they're undone when it's stopped.
    pub changes: Vec<Change>,
    /// What undoes it, run one after the other. Nothing for a default being written into the
    /// rows, which the rows not reached read all the same.
    pub back: Vec<String>,
    /// How it is once it's undone, or left: "country is String again".
    pub then: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum On {
    /// `MODIFY COLUMN`
    Type,
    /// `MATERIALIZE COLUMN`
    Fill,
    /// `MATERIALIZE INDEX`
    Index,
}

impl Several {
    /// Whether the server goes through the table's rows for it.
    pub fn goes_through_rows(&self) -> bool {
        !self.works.is_empty()
    }
}

/// "a, b and c".
pub fn list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

// ---------- The plan ----------

/// The engine's kept in pieces, each of them sorted, that are rewritten to change them.
pub fn in_pieces(s: &Structure) -> bool {
    s.storage.as_ref().is_some_and(|k| k.engine.ends_with("MergeTree"))
}

/// One thing the commit does, and where it goes.
#[derive(Default)]
struct Op {
    /// The statement it's in, counted from 0; those left empty fall away.
    at: usize,
    /// Its place in there.
    rank: usize,
    parts: Vec<String>,
    /// `MATERIALIZE …`, which goes last: 26.12 doesn't take in what's after it until it's done.
    last: Vec<String>,
    makes: Vec<Made>,
    work: Option<Work>,
    aside: Option<(String, String)>,
    lent: Option<String>,
}

const DROPS: usize = 0;
const RENAMES: usize = 1;
const ADDS: usize = 2;
const PLACED: usize = 3; // And one more for each column there is, in their order.

fn new(text: impl Into<String>) -> (String, bool) {
    (text.into(), true)
}

fn said(text: impl Into<String>) -> (String, bool) {
    (text.into(), false)
}

/// ` DEFAULT 'web'`, or what an ephemeral column has in its place.
fn default_clause(default: &str) -> String {
    if default.starts_with("EPHEMERAL") { format!(" {default}") } else { format!(" DEFAULT {default}") }
}

fn is_null(default: &str) -> bool {
    default.trim().eq_ignore_ascii_case("NULL")
}

/// A new column as `ADD COLUMN` and `CREATE TABLE` have it: its type says whether it takes NULL.
fn column_def(c: &NewColumn) -> String {
    let mut def = format!("{} {}", D.quote(&c.name), c.type_name.trim());
    if let Some(default) = c.default.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
        def.push_str(&default_clause(default));
    }
    if let Some(comment) = &c.comment {
        def.push_str(&format!(" COMMENT {}", D.text_literal(comment)));
    }
    def
}

/// `INDEX i (a, b) TYPE minmax`, which `ADD` can go before.
fn index_line(a: &Alter, x: &NewIndex, table: &TableRef, s: &Structure) -> String {
    let columns: Vec<String> = x.columns.iter().map(|c| D.quote(&a.name_of(c))).collect();
    let on = if columns.len() == 1 { columns.concat() } else { format!("({})", columns.join(", ")) };
    format!("INDEX {} {on} TYPE {}", D.quote(&a.index_name(x, &table.name, s)), method(x))
}

/// Its kind, as the server has it.
pub fn method(x: &NewIndex) -> &str {
    x.method.as_deref().map(str::trim).filter(|m| !m.is_empty()).unwrap_or("minmax")
}

fn check_line(name: &str, expression: &str) -> String {
    format!("CONSTRAINT {} CHECK {}", D.quote(name), expression.trim())
}

/// The table's own indexes and checks that go with a column that's deleted, for they're on it.
fn go_with<'a>(a: &Alter, s: &'a Structure, column: &str) -> (Vec<&'a Index>, Vec<&'a Check>) {
    let indexes = s.indexes.iter().filter(|x| !a.dropped_indexes.contains(&x.name));
    let checks = s.checks.iter().filter(|c| !a.dropped_checks.contains(&check_id(c)));
    (
        indexes.filter(|x| names(&x.columns, column)).collect(),
        checks.filter(|c| names(&c.expression, column)).collect(),
    )
}

/// Which columns are renamed and to what, each once its new name isn't another's any more; and
/// whether that takes a second statement, as two that swap names do.
fn renames(a: &Alter, s: &Structure) -> (Vec<Op>, bool) {
    let mut left = a.live_renames();
    let (mut ops, mut later) = (Vec::new(), Vec::new());
    let rename = |at: usize, now: &str, to: &str| Op {
        at,
        rank: RENAMES,
        parts: vec![format!("RENAME COLUMN {} TO {}", D.quote(now), D.quote(to))],
        ..Op::default()
    };
    let made = |from: &str, to: &str| {
        vec![Made {
            badge: Badge::Rename,
            words: vec![said(format!("{from} → ")), new(to)],
            change: Change::Renamed(from.to_owned()),
        }]
    };
    while let Some((from, to)) = {
        let free = |(from, to): &(&String, &String)| !left.keys().any(|k| k != *from && k == *to);
        left.iter().find(free).or_else(|| left.iter().next()).map(|(f, t)| (f.clone(), t.clone()))
    } {
        left.remove(&from);
        if left.contains_key(&to) {
            // Names swapped round: one of them waits under another.
            let now = a.put_aside(&from, s);
            ops.push(Op { aside: Some((from.clone(), now.clone())), ..rename(0, &from, &now) });
            later.push(Op { makes: made(&from, &to), ..rename(1, &now, &to) });
        } else {
            ops.push(Op { makes: made(&from, &to), ..rename(0, &from, &to) });
        }
    }
    let twice = !later.is_empty();
    ops.extend(later);
    (ops, twice)
}

/// The statements that make the staged changes of a table that's there.
pub fn plan(a: &Alter, table: &TableRef, s: &Structure) -> Result<Plan, String> {
    let t = D.qualified(table);
    let alone = |part: &str| format!("ALTER TABLE {t} {part}");
    let q = |n: &str| D.quote(n);
    let pieces = in_pieces(s);
    let mut ops: Vec<Op> = Vec::new();

    // What's over in a moment, and must not be stopped.
    for name in &a.dropped_indexes {
        ops.push(Op {
            rank: DROPS,
            parts: vec![format!("DROP INDEX {}", q(name))],
            makes: vec![Made {
                badge: Badge::Drop,
                words: vec![said("index "), new(name)],
                change: Change::DroppedIndex(name.clone()),
            }],
            ..Op::default()
        });
    }
    let (mut gone_indexes, mut gone_checks) = (BTreeSet::new(), BTreeSet::new());
    for name in &a.dropped {
        let (indexes, checks) = go_with(a, s, name);
        let mut parts = Vec::new();
        let mut words = vec![said("column "), new(name)];
        for x in indexes.into_iter().filter(|x| gone_indexes.insert(x.name.clone())) {
            parts.push(format!("DROP INDEX {}", q(&x.name)));
            words.push(said(format!(", and the index {}, which is on it", x.name)));
        }
        for c in checks.into_iter().filter(|c| gone_checks.insert(check_id(c))) {
            parts.push(format!("DROP CONSTRAINT {}", q(&check_id(c))));
            words.push(said(format!(", and the check {}, which names it", check_id(c))));
        }
        parts.push(format!("DROP COLUMN {}", q(name)));
        let makes = vec![Made { badge: Badge::Drop, words, change: Change::Dropped(name.clone()) }];
        ops.push(Op { rank: DROPS, parts, makes, ..Op::default() });
    }
    let (renamed_ops, twice) = renames(a, s);
    ops.extend(renamed_ops);
    // Once every column has its own name; and once nothing's left that can't be stopped.
    let ready = usize::from(twice);
    let slow = if ops.is_empty() { ready } else { ready + 1 };

    for name in &a.dropped_checks {
        ops.push(Op {
            rank: DROPS,
            parts: vec![format!("DROP CONSTRAINT {}", q(name))],
            makes: vec![Made {
                badge: Badge::Drop,
                words: vec![said("check "), new(name)],
                change: Change::DroppedCheck(name.clone()),
            }],
            ..Op::default()
        });
    }

    // Columns, in the order they'll have. Each new or changed one, and the statement it's in.
    let order: Vec<ColumnRef> = a
        .columns_in_order(s)
        .into_iter()
        .filter(|c| !matches!(c, ColumnRef::Existing(n) if a.dropped.contains(n)))
        .collect();
    let mut there: HashMap<ColumnRef, usize> = HashMap::new();
    let fills = |c: &NewColumn| pieces && c.default.as_ref().is_some_and(|d| !d.starts_with("EPHEMERAL"));
    // Those that go at the end keep their order, so they go in together.
    let adds = if a.added.iter().any(fills) { slow } else { ready };
    for (n, key) in order.iter().enumerate() {
        let moved = a.moved.contains(key);
        let before = n.checked_sub(1).map(|n| &order[n]);
        let place = moved.then(|| match before {
            Some(before) => format!(" AFTER {}", q(&a.name_of(before))),
            None => " FIRST".to_owned(),
        });
        let after = before.filter(|_| moved).and_then(|b| there.get(b)).copied().unwrap_or(0);
        let rank = PLACED + n;
        match key {
            ColumnRef::Added(id) => {
                let Some(c) = a.added.iter().find(|c| c.id == *id) else { continue };
                let at = adds.max(after);
                there.insert(key.clone(), at);
                let filled = fills(c);
                let comment = c.comment.iter().map(|text| said(format!(", “{text}”")));
                let default = c.default.iter().map(|value| {
                    said(if filled {
                        format!(", {value} in the rows there are")
                    } else {
                        format!(", {value}")
                    })
                });
                let words = vec![said("column "), new(&c.name), said(format!(", {}", c.type_name.trim()))];
                ops.push(Op {
                    at,
                    rank: if moved { rank } else { ADDS },
                    parts: vec![format!("ADD COLUMN {}{}", column_def(c), place.unwrap_or_default())],
                    last: filled.then(|| format!("MATERIALIZE COLUMN {}", q(&c.name))).into_iter().collect(),
                    makes: vec![Made {
                        badge: Badge::Add,
                        words: words.into_iter().chain(default).chain(comment).collect(),
                        change: Change::Added(*id),
                    }],
                    work: filled.then(|| Work {
                        on: On::Fill,
                        name: c.name.clone(),
                        changes: Vec::new(),
                        back: Vec::new(),
                        then: format!(
                            "{} is there, but its default isn't written into every row yet: those read it all \
                             the same, until it's changed",
                            c.name
                        ),
                    }),
                    ..Op::default()
                });
            }
            ColumnRef::Existing(name) => {
                let Some(c) = s.columns.iter().find(|c| c.name == *name) else { continue };
                // After the rename: the two can't be in one statement.
                let first = ready.max(usize::from(a.renamed.contains_key(name)) * (ready + 1)).max(after);
                let changed = change(a, c, first, slow, rank, place, &alone);
                if let Some(at) = changed.iter().map(|op| op.at).max() {
                    there.insert(key.clone(), at);
                }
                ops.extend(changed);
            }
        }
    }
    let last = PLACED + order.len();
    for (name, comment) in a.comments.iter().filter(|(c, _)| !a.dropped.contains(*c)) {
        let now = a.renamed.get(name).unwrap_or(name);
        let text = D.text_literal(comment.as_deref().unwrap_or(""));
        ops.push(Op {
            at: ready,
            rank: last,
            parts: vec![format!("COMMENT COLUMN {} {text}", q(now))],
            makes: vec![Made {
                badge: Badge::Comment,
                words: vec![said(format!("{now}: ")), new(comment.as_deref().unwrap_or("no comment"))],
                change: Change::Comment(name.clone()),
            }],
            ..Op::default()
        });
    }
    let since = |key: &ColumnRef| there.get(key).copied().unwrap_or(0);
    for x in &a.new_indexes {
        let name = a.index_name(x, &table.name, s);
        let on: Vec<String> = x.columns.iter().map(|c| a.name_of(c)).collect();
        ops.push(Op {
            at: x.columns.iter().map(since).max().unwrap_or(0).max(slow),
            rank: last + 1,
            parts: vec![format!("ADD {}", index_line(a, x, table, s))],
            last: vec![format!("MATERIALIZE INDEX {}", q(&name))],
            makes: vec![Made {
                badge: Badge::Add,
                words: vec![
                    said("index "),
                    new(&name),
                    said(format!(" on {}, {}", on.join(", "), method(x))),
                ],
                change: Change::NewIndex(x.id),
            }],
            work: Some(Work {
                on: On::Index,
                name: name.clone(),
                changes: vec![Change::NewIndex(x.id)],
                back: vec![alone(&format!("DROP INDEX {}", q(&name)))],
                then: format!("the index {name} isn't there"),
            }),
            ..Op::default()
        });
    }
    for c in &a.new_checks {
        let name = a.check_name(c, &table.name, s);
        let on = order.iter().filter(|key| names(&c.expression, &a.name_of(key)));
        ops.push(Op {
            at: on.map(since).max().unwrap_or(0).max(ready),
            rank: last + 2,
            parts: vec![format!("ADD {}", check_line(&name, &c.expression))],
            makes: vec![Made {
                badge: Badge::Add,
                words: vec![said("check "), new(&name), said(format!(": {}", c.expression.trim()))],
                change: Change::NewCheck(c.id),
            }],
            ..Op::default()
        });
    }
    Ok(Plan { steps: statements(ops, &t), rebuild: false })
}

/// What changes a column that's there: its type, whether it takes NULL, its default and its place.
/// They're one change to the server, but for a default that's taken off, which goes on its own.
fn change(
    a: &Alter,
    c: &ColumnDef,
    first: usize,
    slow: usize,
    rank: usize,
    place: Option<String>,
    alone: &impl Fn(&str) -> String,
) -> Vec<Op> {
    let name = &c.name;
    let now = a.renamed.get(name).unwrap_or(name);
    let q = D.quote(now);
    let to = type_now(a, c);
    let retypes = to != c.type_name;
    let staged = a.defaults.get(name);
    let sets = staged.and_then(|d| d.as_deref());
    let made = |badge, words, change| Made { badge, words, change };
    let mut makes = Vec::new();
    if a.retyped.contains_key(name) && retypes {
        let words = vec![said(format!("{now}: {} → ", D.type_label(&c.type_name))), new(D.type_label(&to))];
        makes.push(made(Badge::Type, words, Change::Retyped(name.clone())));
    }
    if let Some(allows) = a.nullable.get(name).filter(|_| retypes) {
        let words = vec![said(format!("{now}: ")), new(if *allows { "takes NULL" } else { "takes no NULL" })];
        makes.push(made(Badge::Null, words, Change::Nullable(name.clone())));
    }
    let default = staged.map(|value| {
        let words = vec![
            said(format!("{now}: {} → ", c.default.as_deref().unwrap_or("no default"))),
            new(value.as_deref().unwrap_or("no default")),
        ];
        made(Badge::Default, words, Change::Default(name.clone()))
    });
    let place_made = place.as_ref().map(|place| {
        let where_to = match place.strip_prefix(" AFTER ") {
            Some(before) => format!("after {}", named(before)),
            None => "first".to_owned(),
        };
        made(
            Badge::Move,
            vec![said(format!("{now}: ")), new(where_to)],
            Change::Moved(ColumnRef::Existing(name.clone())),
        )
    });
    // The default that's there while the type changes: the new one, or its own.
    let kept = sets.or(c.default.as_deref().filter(|_| !matches!(staged, Some(None))));
    // A column that's to take no NULL has to have something for one, there or not.
    let lends = retypes
        && nullable(&c.type_name)
        && !nullable(&to)
        && c.automatic.is_none()
        && sets.is_none()
        && kept.is_none_or(is_null);
    let word = if c.default.as_deref().is_some_and(|d| d.starts_with("EPHEMERAL")) {
        "EPHEMERAL"
    } else {
        "DEFAULT"
    };
    let takes_off = |word: &str| format!("MODIFY COLUMN {q} REMOVE {word}");

    let mut ops = Vec::new();
    let mut at = first;
    if matches!(staged, Some(None)) && !lends {
        ops.push(Op {
            at,
            rank,
            parts: vec![takes_off(word)],
            makes: default.clone().into_iter().collect(),
            ..Op::default()
        });
        at += 1;
    }
    let whole = retypes || place.is_some();
    if !whole && sets.is_none() {
        return ops;
    }
    if retypes {
        at = at.max(slow);
    }
    let mut part = format!("MODIFY COLUMN {q}");
    if whole {
        part.push_str(&format!(" {to}"));
    }
    let lent = lends.then(|| starts_at(&to));
    if let Some(value) = lent.as_deref().or(sets) {
        part.push_str(&default_clause(value));
    }
    part.push_str(&place.unwrap_or_default());
    // What it's changed back to when it's stopped, and which of these are pending again.
    let work = retypes.then(|| {
        let mut back = format!("MODIFY COLUMN {q} {}", c.type_name);
        if let Some(was) = &c.default {
            back.push_str(&default_clause(was));
        }
        let mut back = vec![alone(&back)];
        if c.default.is_none() && (lends || sets.is_some()) {
            back.push(alone(&takes_off("DEFAULT")));
        }
        let mut changes: Vec<Change> = makes.iter().map(|m: &Made| m.change.clone()).collect();
        changes.extend(sets.map(|_| Change::Default(name.clone())));
        let then = format!("{now} is {} again", D.type_label(&c.type_name));
        Work { on: On::Type, name: now.clone(), changes, back, then }
    });
    if sets.is_some() {
        makes.extend(default.clone());
    }
    makes.extend(place_made);
    let lent_to = lends.then(|| name.clone());
    ops.push(Op { at, rank, parts: vec![part], makes, work, lent: lent_to, ..Op::default() });
    if lends {
        // As it is now, or as it's to be: with none.
        let words =
            vec![said(format!("{now}: ")), new("no default"), said(", as ClickHouse needs one to change it")];
        let taken_off = Made { badge: Badge::Default, words, change: Change::Default(name.clone()) };
        let makes = vec![default.unwrap_or(taken_off)];
        ops.push(Op { at: at + 1, rank, parts: vec![takes_off("DEFAULT")], makes, ..Op::default() });
    }
    ops
}

/// The statements, from what goes in each.
fn statements(ops: Vec<Op>, table: &str) -> Vec<Step> {
    let mut by: BTreeMap<usize, Vec<Op>> = BTreeMap::new();
    for op in ops {
        by.entry(op.at).or_default().push(op);
    }
    by.into_values()
        .map(|mut ops| {
            ops.sort_by_key(|op| op.rank);
            let mut parts: Vec<String> = ops.iter().flat_map(|op| op.parts.clone()).collect();
            parts.extend(ops.iter().flat_map(|op| op.last.clone()));
            let sql = match parts.as_slice() {
                [one] => format!("ALTER TABLE {table} {one}"),
                many => format!("ALTER TABLE {table}\n  {}", many.join(",\n  ")),
            };
            let mut several = Several::default();
            for op in ops {
                several.makes.extend(op.makes);
                several.works.extend(op.work);
                several.aside.extend(op.aside);
                several.lent.extend(op.lent);
            }
            step(Badge::Change, sql, Some(several))
        })
        .collect()
}

fn step(badge: Badge, sql: String, several: Option<Several>) -> Step {
    Step { badge, preview: format!("{sql};"), run: vec![sql], change: None, aside: None, several }
}

// ---------- A new table ----------

/// The columns, by name, that a new table is sorted by and that are still there.
pub fn sorted_by(a: &Alter) -> Vec<String> {
    let ids = a.create.iter().flat_map(|t| &t.keeps.sorted);
    ids.filter_map(|id| a.added.iter().find(|c| c.id == *id)).map(|c| c.name.clone()).collect()
}

/// The statement that makes it, laid out as the server writes one out.
pub fn create_plan(a: &Alter, table: &TableRef, s: &Structure) -> Plan {
    let keeps = a.create.as_ref().map(|new| new.keeps.clone()).unwrap_or_default();
    let t = match (table.name.is_empty(), &table.schema) {
        (true, Some(schema)) => format!("{}.…", D.quote(schema)),
        (true, None) => "…".to_owned(),
        (false, _) => D.qualified(table),
    };
    let columns = a.columns_in_order(s);
    let mut lines: Vec<String> = columns
        .iter()
        .filter_map(|c| match c {
            ColumnRef::Added(id) => a.added.iter().find(|x| x.id == *id),
            ColumnRef::Existing(_) => None,
        })
        .map(column_def)
        .collect();
    lines.extend(a.new_indexes.iter().map(|x| index_line(a, x, table, s)));
    lines.extend(a.new_checks.iter().map(|c| check_line(&a.check_name(c, &table.name, s), &c.expression)));
    let mut sql =
        format!("CREATE TABLE {t}\n(\n    {}\n)\nENGINE = {}", lines.join(",\n    "), keeps.engine.name());
    let split = keeps.split.and_then(|(span, id)| Some((span, a.added.iter().find(|c| c.id == id)?)));
    if let Some((span, c)) = split {
        sql.push_str(&format!("\nPARTITION BY {}", span.of(&D.quote(&c.name))));
    }
    let sorted: Vec<String> = sorted_by(a).iter().map(|c| D.quote(c)).collect();
    sql.push_str(&match sorted.as_slice() {
        [] => "\nORDER BY tuple()".to_owned(),
        [one] => format!("\nORDER BY {one}"),
        many => format!("\nORDER BY ({})", many.join(", ")),
    });
    Plan { steps: vec![step(Badge::Create, sql, None)], rebuild: false }
}

// ---------- What can't run ----------

/// Why a column stays as it is, in a sentence, when the table is kept by it: with whether that's
/// so of its type too, and its name.
pub struct Held {
    pub text: String,
    pub name: bool,
    pub type_name: bool,
}

pub fn held(s: &Structure, label: &str, column: &str) -> Option<Held> {
    let by: Vec<&Hold> = s
        .storage
        .iter()
        .flat_map(|k| &k.held)
        .filter(|(c, _)| s.columns.get(*c).is_some_and(|c| c.name == column))
        .map(|(_, by)| by)
        .collect();
    let has = |hold: Hold| by.contains(&&hold);
    let mut how = Vec::new();
    how.extend(has(Hold::Sorted).then_some("sorted"));
    how.extend(has(Hold::Split).then_some("split"));
    how.extend(has(Hold::Sampled).then_some("sampled"));
    let can = "it can be moved, or get a comment or default, but not be";
    if !how.is_empty() {
        let how: Vec<String> = how.into_iter().map(str::to_owned).collect();
        let text = format!("{label} is {} by {column}: {can} renamed, retyped or deleted.", list(&how));
        return Some(Held { text, name: true, type_name: true });
    }
    let projection = by.iter().find_map(|h| match h {
        Hold::Projection(name) => Some(name),
        _ => None,
    });
    if let Some(name) = projection {
        let text =
            format!("{label}'s projection {name} is made of {column}: {can} renamed, retyped or deleted.");
        return Some(Held { text, name: true, type_name: true });
    }
    if has(Hold::Engine) {
        let engine = s.storage.as_ref().map_or("", |k| k.engine.as_str());
        let text = format!("{engine} goes by {column}: it can't be renamed or deleted.");
        return Some(Held { text, name: true, type_name: false });
    }
    // The server renames it there too.
    has(Hold::Ttl).then(|| Held {
        text: format!(
            "{column} says when rows or values of {label} are deleted (its TTL), so it has to stay."
        ),
        name: false,
        type_name: false,
    })
}

/// More values for one is a change that a column the table is kept by takes too.
pub fn is_enum(type_name: &str) -> bool {
    base(type_name).starts_with("Enum")
}

fn both_enums(from: &str, to: &str) -> bool {
    is_enum(from) && is_enum(to)
}

/// What the staged changes run into on ClickHouse, beside what's so on any database.
pub fn troubles(a: &Alter, table: &TableRef, label: &str, s: &Structure) -> Vec<Trouble> {
    let mut out: Vec<Trouble> = Vec::new();
    let mut add =
        |block: bool, text: String, change: Option<Change>| out.push(Trouble { block, text, change });
    let added = a.added.iter().map(|c| (c.type_name.clone(), Change::Added(c.id)));
    let changed = s.columns.iter().filter(|c| !a.dropped.contains(&c.name)).filter_map(|c| {
        let to = type_now(a, c);
        let by_type = a.retyped.contains_key(&c.name);
        let change = if by_type { Change::Retyped } else { Change::Nullable };
        (to != c.type_name).then(|| (to, change(c.name.clone())))
    });
    for (to, change) in added.chain(changed) {
        if let Some(why) = cant_be_null(&to) {
            add(true, why, Some(change));
        }
    }
    let type_of = |key: &ColumnRef| match key {
        ColumnRef::Existing(n) => s.columns.iter().find(|c| c.name == *n).map(|c| type_now(a, c)),
        ColumnRef::Added(id) => a.added.iter().find(|c| c.id == *id).map(|c| c.type_name.clone()),
    };
    let engine = match &a.create {
        Some(new) => new.keeps.engine.name(),
        None => s.storage.as_ref().map_or("", |k| k.engine.as_str()),
    };
    for x in &a.new_indexes {
        let change = Some(Change::NewIndex(x.id));
        if !engine.ends_with("MergeTree") {
            add(true, format!("A table kept by {engine} has no indexes."), change);
            continue;
        }
        if x.method.as_deref().is_some_and(|m| m.trim().is_empty()) {
            add(true, "Say which kind of index it is.".to_owned(), change.clone());
        }
        for key in &x.columns {
            if let Some(t) = type_of(key).filter(|t| cant_index(method(x), t)) {
                let kind = method(x).split('(').next().unwrap_or("");
                add(
                    true,
                    format!("A {kind} index can't be on {}, which is {}.", a.name_of(key), D.type_label(&t)),
                    change.clone(),
                );
            }
        }
    }
    for c in &a.new_checks {
        if !engine.ends_with("MergeTree") {
            add(true, format!("A table kept by {engine} has no checks."), Some(Change::NewCheck(c.id)));
        }
    }
    if let Some(new) = &a.create {
        let by = |id: &u64| a.added.iter().find(|c| c.id == *id);
        for c in new.keeps.sorted.iter().filter_map(by) {
            let change = Some(Change::Added(c.id));
            if nullable(&c.type_name) {
                add(
                    true,
                    format!("{} allows NULL, and ClickHouse can't sort a table by that.", c.name),
                    change,
                );
            } else if unsortable(&c.type_name) {
                let t = D.type_label(&c.type_name);
                add(true, format!("{} is {t}, and ClickHouse can't sort a table by that.", c.name), change);
            }
        }
        if let Some((span, c)) = new.keeps.split.as_ref().and_then(|(span, id)| Some((span, by(id)?)))
            && !is_date(&c.type_name)
        {
            let what = if nullable(&c.type_name) { "allows NULL" } else { "isn't a date" };
            let text = format!("{} {what}, so the table can't be split by its {}.", c.name, span.name());
            add(true, text, Some(Change::Added(c.id)));
        }
        if new.keeps.engine != Engine::Plain && sorted_by(a).is_empty() {
            add(false, new.keeps.engine.about(&[]), None);
        }
        return out;
    }

    let database = table.schema.as_deref().unwrap_or("");
    let fillers = s.storage.as_ref().map_or(&[][..], |k| &k.filled_by);
    let view = |v: &crate::db::structure::Dependent| {
        format!("{} {}", if v.materialized { "The materialized view" } else { "The view" }, v.label)
    };
    let taken = |v: &crate::db::structure::Dependent, column: &str| {
        format!("{} uses {column} by name, so it will use the column that takes the name.", view(v))
    };
    let stays = |x: &str| s.columns.iter().any(|c| c.name != x && !a.dropped.contains(&c.name));
    for name in &a.dropped {
        let change = || Some(Change::Dropped(name.clone()));
        if let Some(h) = held(s, label, name) {
            add(true, h.text, change());
            continue;
        }
        if !stays(name) {
            let text =
                format!("{name} is the last of {label}'s columns, and ClickHouse needs one of them to stay.");
            add(true, text, change());
        }
        for v in s.views.iter().filter(|v| v.uses.contains(name)) {
            let text = if v.materialized {
                format!("{} reads {name}, so ClickHouse won't delete it. Change the view first.", view(v))
            } else if a.taken_again(name) {
                taken(v, name)
            } else {
                format!("{} reads {name}, and fails from then on, until it's changed.", view(v))
            };
            add(v.materialized, text, change());
        }
        for f in fillers.iter().filter(|f| f.columns.contains(name)) {
            let text = format!(
                "The materialized view {} writes to {name}. What it has for it is lost from then on.",
                f.label
            );
            add(false, text, change());
        }
    }
    for (name, to) in a.live_renames() {
        let change = || Some(Change::Renamed(name.clone()));
        if let Some(h) = held(s, label, &name).filter(|h| h.name) {
            add(true, h.text, change());
            continue;
        }
        for v in s.views.iter().filter(|v| v.uses.contains(&name)) {
            let all = reads(&v.definition, database, &table.name, &[]).1;
            let text = match (v.materialized, all) {
                // The server takes it, and so do inserts: nothing says that the view gets less.
                (true, true) => format!(
                    "{} takes every column of {label}. With {name} renamed, its own {name} would be left empty \
                     from then on. Change the view first.",
                    view(v)
                ),
                (true, false) => format!(
                    "{} reads {name}. With it renamed, every insert into {label} would fail. Change the view first.",
                    view(v)
                ),
                (false, true) => continue,
                (false, false) if a.taken_again(&name) => taken(v, &name),
                (false, false) => {
                    format!("{} reads {name} by name, and fails until it's changed to use {to}.", view(v))
                }
            };
            add(v.materialized, text, change());
        }
        for f in fillers.iter().filter(|f| f.columns.contains(&name)) {
            // By its name: it finds none, and nothing says so.
            let text = format!(
                "The materialized view {} writes to {name} by that name. Renamed, it would be left empty from \
                 then on. Change the view first.",
                f.label
            );
            add(true, text, change());
        }
    }
    for c in s.columns.iter().filter(|c| !a.dropped.contains(&c.name)) {
        let to = type_now(a, c);
        if to == c.type_name {
            continue;
        }
        let by_type = a.retyped.contains_key(&c.name);
        let change = || Some(if by_type { Change::Retyped } else { Change::Nullable }(c.name.clone()));
        // More values for an enum is the one change it takes, as it's only a list of names.
        if let Some(h) = held(s, label, &c.name).filter(|h| h.type_name && !both_enums(&c.type_name, &to)) {
            add(true, h.text, change());
            continue;
        }
        for v in s.views.iter().filter(|v| v.materialized && v.uses.contains(&c.name)) {
            let text = format!(
                "{} reads {}, and gets it as {} from then on. If it can't work with that, inserts into {label} fail.",
                view(v),
                c.name,
                D.type_label(&to)
            );
            add(false, text, change());
        }
        for f in fillers.iter().filter(|f| f.columns.contains(&c.name)) {
            let text = format!(
                "The materialized view {} writes to {}. If what it has doesn't fit in {}, new rows of the table \
                 it reads are refused.",
                f.label,
                c.name,
                D.type_label(&to)
            );
            add(false, text, change());
        }
    }
    // Those that keep rows one after the other in files, and never go back to them.
    if matches!(engine, "Log" | "TinyLog" | "StripeLog") {
        let changed = plan(a, table, s).map(|p| p.steps).unwrap_or_default();
        let made = changed.into_iter().filter_map(|s| s.several).flat_map(|s| s.makes);
        if let Some(m) = made.into_iter().find(|m| m.badge != Badge::Comment) {
            let text = format!(
                "ClickHouse can rename, empty and delete a {engine} table, but not change its columns."
            );
            add(true, text, Some(m.change));
        }
    }
    out
}

// ---------- Checking the rows ----------

/// Whether a default is a value as it's written, and not something to work out.
fn is_plain(default: &str) -> bool {
    let all = parts(default);
    let all = match all.as_slice() {
        [sign, rest @ ..] if matches!(&default[sign.range.clone()], "-" | "+") => rest,
        all => all,
    };
    matches!(all, [t] if matches!(t.kind, Kind::Str | Kind::Number))
}

/// The probes the staged changes need, each with its change.
pub fn probes(a: &Alter, s: &Structure) -> Vec<(Probe, Change)> {
    let mut out = Vec::new();
    let default = |column: &str, value: &str, to: &str| {
        let made = is_plain(value).then(|| Probe::Default {
            column: column.to_owned(),
            default: value.trim().to_owned(),
            to: to.to_owned(),
        });
        made.into_iter()
    };
    for c in a.added.iter().filter(|c| !c.name.is_empty()) {
        let value = c.default.iter().flat_map(|value| default(&c.name, value, c.type_name.trim()));
        out.extend(value.map(|p| (p, Change::Added(c.id))));
    }
    if a.create.is_some() {
        return out;
    }
    for c in s.columns.iter().filter(|c| !a.dropped.contains(&c.name)) {
        let to = type_now(a, c);
        let by_type = a.retyped.contains_key(&c.name);
        let change = if by_type { Change::Retyped } else { Change::Nullable };
        let staged = a.defaults.get(&c.name);
        if to != c.type_name {
            if nullable(&c.type_name) && !nullable(&to) {
                out.push((Probe::NotNull { column: c.name.clone() }, change(c.name.clone())));
            }
            // NULL allowed, and nothing else, changes no value.
            if with_null(&c.type_name, true) != with_null(&to, true) {
                let probe = Probe::Type { column: c.name.clone(), from: c.type_name.clone(), to: to.clone() };
                out.push((probe, change(c.name.clone())));
            }
            if let Some(value) = c.default.as_deref().filter(|_| staged.is_none()) {
                out.extend(default(&c.name, value, &to).map(|p| (p, change(c.name.clone()))));
            }
        }
        if let Some(value) = staged {
            let change = Change::Default(c.name.clone());
            let set = value.iter().flat_map(|value| default(&c.name, value, &to));
            out.extend(set.map(|p| (p, change.clone())));
            if in_pieces(s) {
                out.push((Probe::Unwritten { column: c.name.clone() }, change));
            }
        }
    }
    let back: BTreeMap<String, String> =
        a.renamed.iter().map(|(old, new)| (new.clone(), old.clone())).collect();
    for check in &a.new_checks {
        let expression = check.expression.trim();
        let new = a.added.iter().any(|c| names(expression, &c.name));
        if !expression.is_empty() && !new && !expression.contains(';') {
            out.push((Probe::Check { expression: renamed(expression, &back) }, Change::NewCheck(check.id)));
        }
    }
    out
}

/// The query that says how many values a new type changes, and one of them: the values there are,
/// how many read differently, and an example. A value that doesn't convert fails it, and then
/// there's [`unconvertible`].
///
/// Values are compared as text, which is what tells 300 from the 44 it becomes in an `Int8`. A
/// time or a true/false reads another way in every type, so those are changed back again first.
pub(super) fn type_probe(column: &str, from: &str, to: &str, table: &str) -> String {
    let there = |t: &str| is_time(t) || t == "Bool";
    let (x, y) = (base(from), base(to));
    let text = |t: &str| matches!(t, "String" | "FixedString");
    let enum_and_number = x.starts_with("Enum") != y.starts_with("Enum") && !text(x) && !text(y);
    let back = !text(x) && !text(y) && (there(x) || there(y) || enum_and_number);
    let new = format!("CAST({column} AS {to})");
    let differs = if back {
        format!("ifNull(CAST({new} AS {from}) != {column}, true)")
    } else {
        format!("ifNull(toString({new}) != toString({column}), true)")
    };
    format!(
        "SELECT count(), countIf({differs}), anyIf(concat(toString({column}), ' → ', ifNull(toString({new}), \
         'NULL')), {differs}), 0, NULL FROM {table} WHERE {column} IS NOT NULL"
    )
}

/// How many values can't be made the type at all, and up to three of them, once one stopped the
/// query above.
pub(super) fn unconvertible(column: &str, to: &str, table: &str) -> String {
    let c = D.quote(column);
    let bad = format!("accurateCastOrNull({c}, {}) IS NULL", D.text_literal(unwrapped(to)));
    format!(
        "SELECT countIf({bad}), arrayStringConcat(groupUniqArrayIf(3)(leftUTF8(toString({c}), 40), {bad}), ', ') \
         FROM {table} WHERE {c} IS NOT NULL"
    )
}

pub(super) fn default_probe(default: &str, to: &str) -> String {
    format!("SELECT toString(CAST({default} AS {to})), toString({default})")
}

/// How many rows are in pieces that were written before the column was there.
pub(super) fn unwritten_probe(column: &str, table: &TableRef) -> String {
    let database = table.schema.as_deref().map_or("currentDatabase()".to_owned(), |d| D.text_literal(d));
    let its = format!("active AND database = {database} AND table = {}", D.text_literal(&table.name));
    format!(
        "SELECT sum(rows) FROM system.parts WHERE {its} AND name NOT IN (SELECT name FROM \
         system.parts_columns WHERE {its} AND column = {})",
        D.text_literal(column)
    )
}

/// What a probe of ClickHouse's own found, or one that means something else there.
pub(super) fn finding(probe: &Probe, row: &[Option<String>], label: &str) -> Option<Finding> {
    let text = |i: usize| row.get(i).cloned().flatten();
    let n = |i: usize| text(i).and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(0.0) as u64;
    match probe {
        Probe::Default { column, default, to } => {
            let (reads, was) = (text(0).unwrap_or_default(), text(1).unwrap_or_default());
            // `1` is true, and a date may be written more than one way.
            let differs = reads != was && !is_time(base(to)) && base(to) != "Bool";
            let to = D.type_label(to);
            Some(if differs {
                Finding::new(
                    Level::Warn,
                    format!("! reads {reads}"),
                    format!("{column}'s default, {default}, is {reads} as {to}."),
                )
            } else {
                Finding::new(
                    Level::Ok,
                    "✓ its default fits",
                    format!("Checked first, read-only: {column}'s default, {default}, fits {to}."),
                )
            })
        }
        Probe::Unwritten { column } => Some(match n(0) {
            0 => Finding::new(Level::Ok, "", ""),
            rows => Finding::new(
                Level::Warn,
                format!("! {} read it", plural(rows, "row", "rows")),
                format!(
                    "{} of {label} {} from before {column} was added, and {} its default: they'll read the new \
                     one from now on.",
                    plural(rows, "row", "rows"),
                    if rows == 1 { "is" } else { "are" },
                    if rows == 1 { "reads" } else { "read" }
                ),
            ),
        }),
        // It would be added all the same.
        Probe::Check { expression } => Some(match n(0) {
            0 => return None,
            fails => Finding::new(
                Level::Block,
                format!("✕ {} {}", plural(fails, "row", "rows"), if fails == 1 { "fails" } else { "fail" }),
                format!(
                    "{} of {label} {} {expression}: fix {} first. ClickHouse would add the check without a word.",
                    plural(fails, "row", "rows"),
                    if fails == 1 { "fails" } else { "fail" },
                    if fails == 1 { "it" } else { "them" }
                ),
            ),
        }),
        _ => None,
    }
}

/// What's said of values that can't be made the new type.
pub(super) fn unconvertible_finding(column: &str, to: &str, row: &[Option<String>]) -> Option<Finding> {
    let n = row.first()?.as_ref()?.trim().parse::<u64>().ok().filter(|n| *n > 0)?;
    let examples = row.get(1).cloned().flatten().filter(|e| !e.trim().is_empty());
    let examples = examples.map(|e| format!(", e.g. {e}")).unwrap_or_default();
    let (dont, them) = if n == 1 { ("doesn't", "it") } else { ("don't", "them") };
    Some(Finding::new(
        Level::Block,
        format!("✕ {} {dont} fit", thousands(n)),
        format!(
            "{} in {column} {dont} fit in {}{examples}: change {them} first.",
            plural(n, "value", "values"),
            D.type_label(to)
        ),
    ))
}

/// What isn't known when a check on the rows takes too long.
pub(super) fn unchecked(probe: &Probe) -> Option<String> {
    Some(match probe {
        Probe::Type { column, to, .. } => format!(
            "ClickHouse would change values that don't fit without a word, as 300 becomes 44 in an Int8. If one \
             can't be made {} at all, the change stops there, and OttoSQL puts {column} back.",
            D.type_label(to)
        ),
        Probe::NotNull { column } => {
            format!("If a row has NULL in {column}, the change stops there, and OttoSQL puts {column} back.")
        }
        Probe::Check { .. } => "ClickHouse adds a check without looking at the rows there are.".to_owned(),
        _ => return None,
    })
}

// ---------- The DDL after Commit ----------

/// A line among the columns, and those of a projection's under it.
struct Entry {
    text: String,
    mark: Mark,
    items: Vec<Item>,
    more: Vec<(String, Vec<Item>)>,
    column: Option<ColumnRef>,
}

/// Words that start each part of a column's definition after its type.
const CLAUSES: [&str; 11] = [
    "DEFAULT",
    "MATERIALIZED",
    "ALIAS",
    "EPHEMERAL",
    "COMMENT",
    "CODEC",
    "STATISTICS",
    "TTL",
    "SETTINGS",
    "PRIMARY",
    "COLLATE",
];

/// A column's definition with its new type, default and comment, in the order the server has them,
/// and with the names columns have by then. What's in its type isn't a column, whatever its name.
fn edited(
    def: &str,
    renames: &BTreeMap<String, String>,
    type_name: Option<&str>,
    default: Option<Option<&str>>,
    comment: Option<Option<&str>>,
) -> String {
    let all = parts(def);
    let mut depth = 0_usize;
    let mut starts: Vec<(usize, String)> = Vec::new();
    for token in &all[1.min(all.len())..] {
        let text = &def[token.range.clone()];
        match text {
            "(" | "[" => depth += 1,
            ")" | "]" => depth = depth.saturating_sub(1),
            _ if depth == 0 && matches!(token.kind, Kind::Word | Kind::Keyword) => {
                if let Some(word) = CLAUSES.iter().find(|w| w.eq_ignore_ascii_case(text)) {
                    starts.push((token.range.start, (*word).to_owned()));
                }
            }
            _ => {}
        }
    }
    let Some(name) = all.first() else { return def.to_owned() };
    let first = starts.first().map_or(def.len(), |(at, _)| *at);
    let mut out = renamed(&def[..name.range.end], renames);
    out.push_str(&format!(" {}", type_name.unwrap_or(def[name.range.end..first].trim())));
    let clause = |n: usize| {
        let end = starts.get(n + 1).map_or(def.len(), |(at, _)| *at);
        renamed(def[starts[n].0..end].trim(), renames)
    };
    let of_value = ["DEFAULT", "MATERIALIZED", "ALIAS", "EPHEMERAL"];
    let at = |words: &[&str]| starts.iter().position(|(_, w)| words.contains(&w.as_str()));
    let value = match default {
        Some(value) => value.map(|v| default_clause(v).trim().to_owned()),
        None => at(&of_value).map(clause),
    };
    let comment = match comment {
        Some(text) => text.map(|text| format!("COMMENT {}", D.text_literal(text))),
        None => at(&["COMMENT"]).map(clause),
    };
    let rest = (0..starts.len())
        .filter(|n| !of_value.contains(&starts[*n].1.as_str()) && starts[*n].1 != "COMMENT")
        .map(clause);
    for part in value.into_iter().chain(comment).chain(rest) {
        out.push_str(&format!(" {part}"));
    }
    out
}

/// The DDL as it will read after Commit, line by line, those that go kept to strike through.
pub fn after_ddl(a: &Alter, table: &TableRef, s: &Structure) -> Vec<(String, Mark, Vec<Item>)> {
    let renames = a.live_renames();
    let empty = Vec::new();
    let lines: Vec<(&str, &Vec<Item>)> =
        s.ddl.split('\n').zip(s.lines.iter().chain(std::iter::repeat(&empty))).collect();
    let (Some(open), Some(close)) = (
        lines.iter().position(|(l, _)| *l == "("),
        lines.iter().rposition(|(l, _)| l.trim_end_matches(';') == ")"),
    ) else {
        return lines.into_iter().map(|(l, i)| (l.to_owned(), Mark::Same, i.clone())).collect();
    };
    let outside = |(line, items): &(&str, &Vec<Item>)| {
        let now = renamed(line, &renames);
        let mark = if now == *line { Mark::Same } else { Mark::Changed };
        (now, mark, (*items).clone())
    };
    let goes =
        |x: &Index| a.dropped_indexes.contains(&x.name) || a.dropped.iter().any(|c| names(&x.columns, c));
    let check_goes = |c: &Check| {
        a.dropped_checks.contains(&check_id(c)) || a.dropped.iter().any(|x| names(&c.expression, x))
    };
    let mut entries: Vec<Entry> = Vec::new();
    for (line, items) in &lines[open + 1..close] {
        // A projection is written over several lines, each of them further in.
        let further = line.starts_with("     ") || matches!(line.trim(), "(" | ")");
        if let Some(last) = entries.last_mut().filter(|_| further) {
            last.more.push(((*line).to_owned(), (*items).clone()));
            continue;
        }
        let text = line.trim().trim_end_matches(',');
        let (mut now, mut column) = (text.to_owned(), None);
        let mark = match items.first() {
            Some(Item::Column(i)) => {
                let Some(c) = s.columns.get(*i) else { continue };
                column = Some(ColumnRef::Existing(c.name.clone()));
                if a.dropped.contains(&c.name) {
                    Mark::Dropped
                } else {
                    let to = type_now(a, c);
                    now = edited(
                        text,
                        &renames,
                        (to != c.type_name).then_some(to.as_str()),
                        a.defaults.get(&c.name).map(|d| d.as_deref()),
                        a.comments.get(&c.name).map(|d| d.as_deref()),
                    );
                    let moved = a.moved.contains(&ColumnRef::Existing(c.name.clone()));
                    if now != text || moved { Mark::Changed } else { Mark::Same }
                }
            }
            Some(Item::Index(i)) if s.indexes.get(*i).is_some_and(goes) => Mark::Dropped,
            Some(Item::Check(i)) if s.checks.get(*i).is_some_and(check_goes) => Mark::Dropped,
            _ => {
                now = renamed(text, &renames);
                if now != text { Mark::Changed } else { Mark::Same }
            }
        };
        entries.push(Entry { text: now, mark, items: (*items).clone(), more: Vec::new(), column });
    }
    let new = |text: String, column: Option<ColumnRef>| Entry {
        text,
        mark: Mark::Added,
        items: Vec::new(),
        more: Vec::new(),
        column,
    };
    // The columns in their order, then the indexes, the checks and the rest, as the server has them.
    let columns = entries.iter().take_while(|e| e.column.is_some()).count();
    let mut rest = entries.split_off(columns);
    entries.extend(a.added.iter().map(|c| new(column_def(c), Some(ColumnRef::Added(c.id)))));
    let order = a.columns_in_order(s);
    entries.sort_by_key(|e| order.iter().position(|c| Some(c) == e.column.as_ref()).unwrap_or(usize::MAX));
    let indexes = rest.iter().take_while(|e| matches!(e.items.first(), Some(Item::Index(_)))).count();
    let made = a.new_indexes.iter().map(|x| new(index_line(a, x, table, s), None));
    rest.splice(indexes..indexes, made.collect::<Vec<_>>());
    let from = indexes + a.new_indexes.len();
    let checks = rest[from..].iter().take_while(|e| e.text.starts_with("CONSTRAINT")).count();
    let made =
        a.new_checks.iter().map(|c| new(check_line(&a.check_name(c, &table.name, s), &c.expression), None));
    rest.splice(from + checks..from + checks, made.collect::<Vec<_>>());
    entries.extend(rest);

    let mut out: Vec<(String, Mark, Vec<Item>)> = lines[..=open].iter().map(outside).collect();
    let last = entries.iter().rposition(|e| e.mark != Mark::Dropped);
    for (n, entry) in entries.into_iter().enumerate() {
        let comma = if Some(n) == last { "" } else { "," };
        let mut under = entry.more;
        let first = if under.is_empty() {
            format!("    {}{comma}", entry.text)
        } else {
            format!("    {}", entry.text)
        };
        out.push((first, entry.mark, entry.items));
        if let Some((end, _)) = under.last_mut() {
            *end = format!("{}{comma}", end.trim_end_matches(','));
        }
        out.extend(under.into_iter().map(|(line, items)| (line, entry.mark, items)));
    }
    out.extend(lines[close..].iter().map(outside));
    out
}

#[cfg(test)]
mod tests;
