//! What a server says of its tables, from `system.tables`, `system.columns` and
//! `system.functions`, and from `SHOW CREATE TABLE`, which has all the rest: a table's indexes and
//! constraints are read from there, as a login that may read a table needn't have the right to
//! the server's own list of them.
//!
//! Each database has tables of its own, and a window is on one of them.

use std::collections::HashMap;

use futures_util::future::BoxFuture;

use super::said::Trouble;
use super::server::{Server, With};
use super::{ClickhouseDriver, commit, reading};
use crate::db::Failure;
use crate::db::alter::clickhouse;
use crate::db::browse::{Column, Fixed, RowKey, TableInfo, TableRef, column};
use crate::db::catalog::{CardColumns, Catalog, ColumnsAndKey, EveryColumn, Numbering};
use crate::db::check::Details;
use crate::db::dialect::{Dialect, short_enums};
use crate::db::relations::CardColumn;
use crate::db::routines::{
    Argument, Kind as Sort, Object, Returns, Routine, Sequence, clickhouse_call, gone,
};
use crate::db::structure::{
    Check, ColumnDef, Ddl, Dependent, Filler, Hold, Index, IndexKind, Item, Storage, Structure, size,
};
use crate::db::write::Toll;
use crate::editor::sql::{self, Kind, Token};

const D: Dialect = Dialect::Clickhouse;

/// A row's address: the piece its table keeps it in, and how far into it. No two rows share one,
/// but the server moves rows to other pieces as it tidies up.
const ADDRESS: [(&str, &str); 2] = [("_part", "LowCardinality(String)"), ("_part_offset", "UInt64")];

impl Catalog for ClickhouseDriver {
    fn tables(&self) -> BoxFuture<'_, Result<Vec<TableInfo>, Failure>> {
        Box::pin(tables(&self.server))
    }

    fn databases(&self) -> BoxFuture<'_, Result<Vec<String>, Failure>> {
        Box::pin(async {
            let rows = ask(&self.server, DATABASES, &[]).await?;
            Ok(rows.into_iter().map(|mut row| row.text(0)).collect())
        })
    }

    fn columns_and_key<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<ColumnsAndKey, Failure>> {
        Box::pin(columns_and_key(&self.server, table))
    }

    fn structure<'a>(&'a self, table: &'a TableRef) -> BoxFuture<'a, Result<Structure, Failure>> {
        Box::pin(structure(&self.server, table))
    }

    /// Nothing numbers rows but what's in the CREATE TABLE.
    fn numbering<'a>(&'a self, _table: &'a TableRef) -> BoxFuture<'a, Result<Numbering, Failure>> {
        Box::pin(async { Ok(Numbering::default()) })
    }

    fn routines(&self) -> BoxFuture<'_, Result<Vec<Object>, Failure>> {
        Box::pin(async {
            let rows = ask(&self.server, FUNCTIONS, &[]).await?;
            Ok(rows.into_iter().map(|mut row| function(row.text(0))).collect())
        })
    }

    fn routine<'a>(&'a self, object: &'a Object) -> BoxFuture<'a, Result<Routine, Failure>> {
        Box::pin(routine(&self.server, object))
    }

    /// It has none, so none is ever listed.
    fn sequence<'a>(&'a self, object: &'a Object) -> BoxFuture<'a, Result<Sequence, Failure>> {
        Box::pin(async { Err(gone(object)) })
    }

    fn toll<'a>(&'a self, table: &'a TableRef, rows: &'a [RowKey]) -> BoxFuture<'a, Result<Toll, Failure>> {
        Box::pin(async move {
            let database = database_of(&self.server, table);
            let (copied_to, rows) = tokio::join!(
                copied_to(&self.server, table),
                commit::passes(&self.server, database, table, rows)
            );
            Ok(Toll { rows: rows?, copied_to: copied_to? })
        })
    }

    fn card_columns<'a>(&'a self, tables: &'a [TableRef]) -> BoxFuture<'a, Result<CardColumns, Failure>> {
        Box::pin(card_columns(&self.server, tables))
    }

    fn every_column(&self) -> BoxFuture<'_, Result<EveryColumn, Failure>> {
        Box::pin(every_column(&self.server))
    }

    fn server_version(&self) -> BoxFuture<'_, Result<String, Failure>> {
        Box::pin(async { Ok(self.version()) })
    }

    fn schema_details(&self) -> BoxFuture<'_, Result<Details, Failure>> {
        Box::pin(schema_details(&self.server))
    }

    fn schema_mark(&self) -> BoxFuture<'_, Result<String, Failure>> {
        Box::pin(async {
            let row = ask(&self.server, SCHEMA_MARK, &[]).await?.into_iter().next();
            Ok(row.map(|mut row| row.text(0)).unwrap_or_default())
        })
    }
}

// ---- Asking ------------------------------------------------------------------------

/// A row, each value as text.
struct Told(Vec<Option<Box<str>>>);

impl Told {
    fn maybe(&mut self, at: usize) -> Option<String> {
        self.0.get_mut(at).and_then(Option::take).map(String::from).filter(|text| !text.is_empty())
    }

    fn text(&mut self, at: usize) -> String {
        self.maybe(at).unwrap_or_default()
    }

    fn number(&mut self, at: usize) -> Option<u64> {
        self.maybe(at)?.parse().ok()
    }

    fn names(&mut self, at: usize) -> Vec<String> {
        self.maybe(at).and_then(|json| serde_json::from_str(&json).ok()).unwrap_or_default()
    }
}

/// The rows a question of the catalog's gives, `params` being its `{p1:String}` and so on.
async fn ask(server: &Server, sql: &str, params: &[&str]) -> Result<Vec<Told>, Failure> {
    asked(server, sql, reading(&[], params)).await.map_err(Trouble::into_failure)
}

async fn asked(server: &Server, sql: &str, with: With<'_>) -> Result<Vec<Told>, Trouble> {
    let rows = server.ask_with(sql, with, None, None).await?.rows;
    Ok(rows.into_iter().map(|row| Told(row.into_vec())).collect())
}

pub(super) fn database_of<'a>(server: &'a Server, table: &'a TableRef) -> &'a str {
    table.schema.as_deref().unwrap_or(&server.login().database)
}

/// Every table has a column, so one without any isn't there, or isn't this login's to see.
fn no_such(table: &TableRef) -> Failure {
    Failure::new(format!("{} isn't there any more", table.name), "Refresh (⌘R) reads the list again.")
}

// ---- Tables ------------------------------------------------------------------------

/// Without what the server keeps a materialized view's rows in, which the view stands for.
const TABLES: &str = "\
    SELECT name, engine, total_rows, database FROM system.tables \
    WHERE database = currentDatabase() AND NOT is_temporary \
      AND NOT startsWith(name, '.inner.') AND NOT startsWith(name, '.inner_id.') \
    ORDER BY name";

const DATABASES: &str = "\
    SELECT name FROM system.databases \
    WHERE name NOT IN ('system', 'information_schema', 'INFORMATION_SCHEMA') ORDER BY name";

async fn tables(server: &Server) -> Result<Vec<TableInfo>, Failure> {
    let rows = ask(server, TABLES, &[]).await?;
    let info = |mut row: Told| {
        let (name, engine) = (row.text(0), row.text(1));
        TableInfo {
            label: name.clone(),
            table: TableRef { schema: Some(row.text(3)), name, is_view: engine.ends_with("View") },
            estimated_rows: row.number(2),
            materialized: engine == "MaterializedView",
            dictionary: engine == "Dictionary",
            partition_of: None,
        }
    };
    Ok(rows.into_iter().map(info).collect())
}

// ---- A table's columns, order and rows' addresses ----------------------------------

const COLUMNS: &str = "\
    SELECT name, type, default_kind, default_expression, comment, \
           is_in_sorting_key OR is_in_primary_key, is_in_partition_key, is_in_sampling_key \
    FROM system.columns \
    WHERE database = {p1:String} AND table = {p2:String} ORDER BY position";

const TABLE: &str = "\
    SELECT engine, sorting_key, engine_full, create_table_query, toString(uuid), total_bytes, \
           toJSONString(dependencies_database), toJSONString(dependencies_table), \
           toJSONString(loading_dependent_database), toJSONString(loading_dependent_table), \
           (SELECT any(engine) FROM system.databases WHERE name = {p1:String}) \
    FROM system.tables WHERE database = {p1:String} AND name = {p2:String}";

/// What's in `system.tables` of one.
#[derive(Default)]
struct Its {
    engine: String,
    sorting_key: String,
    engine_full: String,
    create: String,
    uuid: String,
    bytes: Option<u64>,
    /// The materialized views that take in what's put in it.
    feeds: Vec<(String, String)>,
    /// What the server couldn't start without it, as a dictionary filled from it: it keeps its
    /// name, and stays.
    needed_by: Vec<(String, String)>,
    /// The engine of the database it's in.
    home: String,
}

/// The views whose query names a table, or that put their rows in it, or could: `{p1}` is empty
/// where a name is written with marks in it.
const READERS: &str = "\
    SELECT database, name, engine, as_select, \
           if(engine = 'MaterializedView', create_table_query, '') AS made FROM system.tables \
    WHERE endsWith(engine, 'View') AND notEmpty(as_select) \
      AND (position(as_select, {p1:String}) > 0 OR position(made, {p1:String}) > 0) \
    ORDER BY database, name";

/// How long a deleted table can be brought back for, in the usual kind of database. No other
/// does but ClickHouse Cloud's ([`CLOUD_KEEPS`]).
const UNDROP: &str = "\
    SELECT toUInt64OrZero(value) FROM system.server_settings \
    WHERE name = 'database_atomic_delay_before_drop_table_sec'";

/// The same in a ClickHouse Cloud database: eight hours. It has a setting of its own for it, which
/// can't be read, but its list of deleted tables says until when (30 Dec 2026).
const CLOUD_KEEPS: u64 = 8 * 3600;

/// For how many seconds a deleted table can be brought back. Nothing where that isn't known.
async fn keeps_deleted(server: &Server) -> Option<u64> {
    let ask = async || {
        let row = ask(server, UNDROP, &[]).await?.into_iter().next();
        Ok::<_, Failure>(row.and_then(|mut row| row.number(0)).filter(|s| *s > 0))
    };
    server.keeps_deleted().get_or_try_init(ask).await.ok().copied().flatten()
}

async fn its(server: &Server, database: &str, name: &str) -> Result<Option<Its>, Failure> {
    let row = ask(server, TABLE, &[database, name]).await?.into_iter().next();
    Ok(row.map(|mut row| Its {
        engine: row.text(0),
        sorting_key: row.text(1),
        engine_full: own_words(row.text(2)),
        create: row.text(3),
        uuid: row.text(4),
        bytes: row.number(5),
        feeds: row.names(6).into_iter().zip(row.names(7)).collect(),
        needed_by: row.names(8).into_iter().zip(row.names(9)).collect(),
        home: row.text(10),
    }))
}

impl Its {
    /// Where a materialized view keeps its rows: another table, or one of its own that the
    /// server made for it.
    fn kept_in(&self, database: &str, name: &str) -> Vec<(String, String)> {
        match target(&self.create, database) {
            Some(other) => vec![other],
            // The second is what a database of the older kind calls it.
            None => [format!(".inner_id.{}", self.uuid), format!(".inner.{name}")]
                .map(|inner| (database.to_owned(), inner))
                .into(),
        }
    }

    /// Whether it's made of pieces that rows have an address in.
    fn in_parts(&self) -> bool {
        self.engine.ends_with("MergeTree")
    }

    /// Whether it may keep its rows a second time in another order: not known without its SQL.
    fn has_projections(&self) -> bool {
        self.create.is_empty() || parts(&self.create).iter().any(|t| is(&self.create, t, "PROJECTION"))
    }
}

impl Its {
    /// Why its rows can't be changed, without an address to find one by.
    fn unchangeable(&self, named: bool) -> String {
        let engine = self.engine.as_str();
        match engine {
            "Log" | "TinyLog" | "StripeLog" => {
                format!("ClickHouse can add rows to a {engine} table, but not change or delete them.")
            }
            _ if self.in_parts() && named => {
                "This table has a column of its own called _part or _part_offset, which is how a row is \
                 found again. So its rows can't be changed here."
                    .to_owned()
            }
            _ if self.in_parts() => {
                "This login can't be told where a row is kept, which is how one is found again. So this \
                 table's rows can't be changed here."
                    .to_owned()
            }
            "" => "The server doesn't say how this table keeps its rows, so they can't be changed here."
                .to_owned(),
            _ => format!(
                "The rows of a {engine} table have no address to find one by again, so they can't be changed \
                 here. New ones can be added."
            ),
        }
    }

    /// The columns its engine goes by as it puts pieces together: `ReplacingMergeTree(version)`.
    fn merged_by(&self) -> Vec<(String, Fixed)> {
        let engine = clauses(&self.engine_full).remove("ENGINE").unwrap_or_default();
        let words = parts(&engine);
        // Not its own name, nor where a copied table's others are, which is in quotes.
        let names = (1..words.len()).filter_map(|at| name_at(&engine, &words, at));
        let first = match self.engine.as_str() {
            name if name.ends_with("VersionedCollapsingMergeTree") => [Fixed::Cancels, Fixed::Newest],
            name if name.ends_with("CollapsingMergeTree") => [Fixed::Cancels; 2],
            name if name.ends_with("ReplacingMergeTree") => [Fixed::Newest, Fixed::Cancels],
            _ => return Vec::new(),
        };
        names.zip(first).collect()
    }
}

/// The materialized views that take in what's put in a table, as people name them.
async fn copied_to(server: &Server, table: &TableRef) -> Result<Vec<String>, Failure> {
    let database = database_of(server, table);
    let feeds = its(server, database, &table.name).await?.map(|its| its.feeds).unwrap_or_default();
    let label = |(there, name)| if there == database { name } else { format!("{there}.{name}") };
    Ok(feeds.into_iter().map(label).collect())
}

/// Where the rows that are read from a table are kept: in it, or for a materialized view where
/// that puts them. `None` when it isn't known, or not this login's to see.
async fn home(server: &Server, database: &str, name: &str) -> Result<Option<(Its, Option<Its>)>, Failure> {
    let Some(own) = its(server, database, name).await? else { return Ok(None) };
    if own.engine == "MaterializedView" {
        for (database, name) in own.kept_in(database, name) {
            if let Some(kept) = its(server, &database, &name).await? {
                return Ok(Some((own, Some(kept))));
            }
        }
    }
    Ok(Some((own, None)))
}

pub(super) async fn columns_and_key(server: &Server, table: &TableRef) -> Result<ColumnsAndKey, Failure> {
    let database = database_of(server, table);
    let at = [database, table.name.as_str()];
    let address =
        format!("SELECT {} FROM {} LIMIT 0", ADDRESS.map(|(name, _)| name).join(", "), D.qualified(table));
    // All at once, as each is a trip.
    let (columns, home, address) = tokio::join!(
        ask(server, COLUMNS, &at),
        home(server, database, &table.name),
        asked(server, &address, reading(&[], &[])),
    );
    let mut all = Vec::new();
    for mut row in columns? {
        let (name, type_name, kind) = (row.text(0), row.text(1), row.text(2));
        let fixed = match (row.text(5).as_str(), row.text(6).as_str()) {
            ("1", _) => Some(Fixed::Sorted),
            (_, "1") => Some(Fixed::Parted),
            _ if type_name.starts_with("AggregateFunction(") => Some(Fixed::State),
            _ => None,
        };
        // One that's only there to work others out from as a row's put in: it can't be read.
        if kind != "EPHEMERAL" {
            let generated = matches!(kind.as_str(), "MATERIALIZED" | "ALIAS");
            // It's in `*` only for who asks for that by a setting.
            all.push(Column { generated, not_in_star: generated, fixed, ..column(name, type_name, false) });
        }
    }
    if all.is_empty() {
        return Err(no_such(table));
    }
    let kept = home?.map(|(own, kept)| kept.unwrap_or(own)).unwrap_or_default();
    // A login with a right to only some of the columns has none to the address: it's asked for to
    // find out. `Merge` and `Distributed` tables have addresses too, those of the tables behind
    // them, which aren't one row's alone.
    let named = all.iter().any(|c| ADDRESS.iter().any(|(name, _)| c.name == *name));
    // Where one could be of a projection's row, and the login can't have the server leave those
    // out ([`super::OF_THE_TABLE`]), none is better than another row's.
    let its_own = server.login().settings || !kept.has_projections();
    let key = if kept.in_parts() && address.is_ok() && !named && its_own { &ADDRESS[..] } else { &[] };
    let fixed = key.is_empty().then(|| kept.unchangeable(named));
    for (name, why) in kept.merged_by() {
        if let Some(column) = all.iter_mut().find(|c| c.name == name && c.fixed.is_none()) {
            column.fixed = Some(why);
        }
    }
    let order = if key.is_empty() { Vec::new() } else { order(&kept, &all) };
    let key = key.iter().map(|(name, type_name)| ((*name).to_owned(), (*type_name).to_owned())).collect();
    let no_delete = kept.has_projections();
    let (apart, indexes) = (Vec::new(), Vec::new());
    Ok(ColumnsAndKey { columns: all, key, order, apart, indexes, fixed, no_delete })
}

/// What it keeps its rows in the order of, a term at a time. Nothing where that takes a column
/// that isn't among those read, or goes from high to low, which its sorting key doesn't say.
fn order(kept: &Its, columns: &[Column]) -> Vec<String> {
    let falls = parts(&kept.engine_full).iter().any(|t| is(&kept.engine_full, t, "DESC"));
    let terms = split(&kept.sorting_key);
    let known = |term: &str| {
        let words = parts(term);
        let its_own =
            |at| name_at(term, &words, at).is_none_or(|name| columns.iter().any(|c| c.name == name));
        (0..words.len()).all(its_own)
    };
    if falls || !terms.iter().all(|term| known(term)) { Vec::new() } else { terms }
}

// ---- Reading its SQL ---------------------------------------------------------------

/// What's in it but spaces.
fn parts(text: &str) -> Vec<Token> {
    sql::tokens(text, D).into_iter().filter(|t| !matches!(t.kind, Kind::Space | Kind::Comment)).collect()
}

fn is(text: &str, token: &Token, word: &str) -> bool {
    matches!(token.kind, Kind::Word | Kind::Keyword) && text[token.range.clone()].eq_ignore_ascii_case(word)
}

/// The name that's at one of an expression's `words`, if it's not a function's.
fn name_at(text: &str, words: &[Token], at: usize) -> Option<String> {
    let t = &words[at];
    let name = match t.kind {
        Kind::Quoted => unquoted(&text[t.range.clone()]),
        Kind::Word | Kind::Keyword => text[t.range.clone()].to_owned(),
        _ => return None,
    };
    let called = words.get(at + 1).is_some_and(|next| &text[next.range.clone()] == "(");
    (!called).then_some(name)
}

/// How many brackets each part is in, those on either side counting as outside.
fn with_depth(text: &str) -> Vec<(Token, usize)> {
    let mut depth = 0_usize;
    let deep = |t: Token| {
        let opens = matches!(&text[t.range.clone()], "(" | "[" | "{");
        let closes = matches!(&text[t.range.clone()], ")" | "]" | "}");
        if closes {
            depth = depth.saturating_sub(1);
        }
        let now = depth;
        depth += usize::from(opens);
        (t, now)
    };
    parts(text).into_iter().map(deep).collect()
}

/// `a, f(b, c)` at the commas that aren't in brackets.
fn split(text: &str) -> Vec<String> {
    let commas = with_depth(text);
    let commas = commas.iter().filter(|(t, depth)| *depth == 0 && &text[t.range.clone()] == ",");
    let mut from = 0;
    let mut out = Vec::new();
    for (comma, _) in commas {
        out.push(text[from..comma.range.start].trim().to_owned());
        from = comma.range.end;
    }
    out.push(text[from..].trim().to_owned());
    out.retain(|term| !term.is_empty());
    out
}

/// `CREATE MATERIALIZED VIEW a.b TO c.d (…) AS …`: the table it puts its rows in, if it's one of
/// its own that was named.
fn target(create: &str, database: &str) -> Option<(String, String)> {
    Some(target_of(create, database)?.0)
}

/// The same with the view's own columns, which go in those of that table by the same names.
fn target_of(create: &str, database: &str) -> Option<((String, String), Vec<String>)> {
    let all = with_depth(create);
    let top: Vec<&Token> = all.iter().filter(|(_, depth)| *depth == 0).map(|(t, _)| t).collect();
    let text = |t: &Token| &create[t.range.clone()];
    // Past its own name, which could be any word.
    let view = top.iter().position(|t| is(create, t, "VIEW"))?;
    let named = if top.get(view + 2).is_some_and(|t| text(t) == ".") { view + 4 } else { view + 2 };
    let rest = &top[named.min(top.len())..];
    let query = rest.iter().position(|t| is(create, t, "AS")).unwrap_or(rest.len());
    let to = rest[..query].iter().position(|t| is(create, t, "TO"))?;
    let name = |at: usize| rest.get(at).map(|t| unquoted(text(t)));
    let (table, end) = match rest.get(to + 2) {
        Some(dot) if text(dot) == "." => ((name(to + 1)?, name(to + 3)?), rest.get(to + 3)?),
        _ => ((database.to_owned(), name(to + 1)?), rest.get(to + 1)?),
    };
    // `(`a` UInt8, `b` String)`: those that come first, and not the names in an Enum or a Tuple.
    let until = rest.get(query).map_or(create.len(), |t| t.range.start);
    let inside: Vec<&(Token, usize)> =
        all.iter().filter(|(t, _)| t.range.start >= end.range.end && t.range.start < until).collect();
    let first = |at: usize| at > 0 && matches!(text(&inside[at - 1].0), "(" | ",");
    let columns = (0..inside.len()).filter(|at| inside[*at].1 == 1 && first(*at));
    Some((table, columns.map(|at| unquoted(text(&inside[at].0))).collect()))
}

/// What starts each part of `MergeTree PARTITION BY … ORDER BY … SETTINGS …`.
const CLAUSES: [&str; 6] = ["PARTITION", "PRIMARY", "ORDER", "SAMPLE", "TTL", "SETTINGS"];

/// How an engine is written, a clause at a time: `ENGINE`'s is its name, `ReplacingMergeTree(v)`.
fn clauses(engine: &str) -> HashMap<&'static str, String> {
    let all = with_depth(engine);
    let starts: Vec<(usize, usize, &str)> = all
        .iter()
        .enumerate()
        .filter(|(_, (_, depth))| *depth == 0)
        .filter_map(|(at, (t, _))| {
            let clause = CLAUSES.into_iter().find(|word| is(engine, t, word))?;
            // `PARTITION BY` and `PRIMARY KEY`; a TTL and SETTINGS are the one word.
            let second = all.get(at + 1).filter(|(t, _)| is(engine, t, "BY") || is(engine, t, "KEY"));
            Some((t.range.start, second.unwrap_or(&all[at]).0.range.end, clause))
        })
        .collect();
    let first = starts.first().map_or(engine.len(), |(at, ..)| *at);
    let mut out = HashMap::from([("ENGINE", engine[..first].trim().to_owned())]);
    for (at, (_, from, clause)) in starts.iter().enumerate() {
        let end = starts.get(at + 1).map_or(engine.len(), |(next, ..)| *next);
        out.entry(clause).or_insert_with(|| engine[*from..end].trim().to_owned());
    }
    out
}

/// An engine and what follows it without where ClickHouse Cloud keeps a table's copies, which it
/// says of every one in the same words:
/// `SharedReplacingMergeTree('/clickhouse/…', '{replica}', version) ORDER BY id`.
fn own_words(engine: String) -> String {
    const COPIES: &str = "('/clickhouse/tables/{uuid}/{shard}', '{replica}'";
    let Some((name, rest)) = engine.split_once(COPIES).filter(|(name, _)| name.starts_with("Shared")) else {
        return engine;
    };
    match rest.strip_prefix(')') {
        Some(rest) => format!("{name}{rest}"),
        None => format!("{name}({}", rest.trim_start_matches([',', ' '])),
    }
}

/// A name without its quotes, as they're written: `` `a\`b` `` or `` `a``b` ``.
pub(crate) fn unquoted(name: &str) -> String {
    let Some(quote) = name.chars().next().filter(|c| matches!(c, '`' | '"')) else { return name.to_owned() };
    let inside = name[1..].strip_suffix(quote).unwrap_or(&name[1..]);
    let mut out = String::with_capacity(inside.len());
    let mut chars = inside.chars();
    while let Some(c) = chars.next() {
        // What's after either of them is as it is.
        out.push(if c == '\\' || c == quote { chars.next().unwrap_or(c) } else { c });
    }
    out
}

// ---- A table's structure -----------------------------------------------------------

/// How a table keeps its rows, or a view those it makes (design/clickhouse.html).
fn storage(
    own: &Its,
    kept: Option<&Its>,
    target: Option<(String, String)>,
    columns: &[ColumnDef],
    held: Vec<(usize, Hold)>,
) -> Option<Storage> {
    let from = kept.unwrap_or(own);
    if from.engine_full.is_empty() {
        return None;
    }
    let mut said = clauses(&from.engine_full);
    let mut facts = vec![("Engine", said.remove("ENGINE").unwrap_or_default())];
    if let Some((database, name)) = target {
        facts.push(("Kept in", format!("{database}.{name}")));
    }
    let terms = split(&from.sorting_key);
    if !terms.is_empty() {
        facts.push(("Sorted by", terms.join(", ")));
    }
    // Only when it's not all of what it's sorted by, as it is unless it's told apart.
    if let Some(key) = said.remove("PRIMARY") {
        facts.push(("Index on", bare(&key).to_owned()));
    }
    let split_by = said.remove("PARTITION").unwrap_or_default();
    if !split_by.is_empty() {
        facts.push(("Split by", bare(&split_by).to_owned()));
    }
    if let Some(when) = said.remove("TTL") {
        // It can also have rows moved, or summed up.
        let deletes = !parts(&when)
            .iter()
            .any(|t| ["TO", "GROUP", "RECOMPRESS", "SET"].iter().any(|w| is(&when, t, w)));
        facts.push((if deletes { "Rows deleted at" } else { "TTL" }, when));
    }
    let its = |term: &String| columns.iter().position(|c| *term == c.name || *term == D.quote(&c.name));
    let words = parts(&split_by);
    let in_split = |c: &ColumnDef| {
        words.iter().enumerate().any(|(at, _)| name_at(&split_by, &words, at).is_some_and(|n| n == c.name))
    };
    Some(Storage {
        facts,
        sorted_by: terms.iter().map(its).collect(),
        split_by: (0..columns.len()).filter(|i| in_split(&columns[*i])).collect(),
        engine: from.engine.clone(),
        held,
        ..Storage::default()
    })
}

/// What a table is kept by of its columns, from how it's written out: `lines` are its columns,
/// and `keys` which of them it's sorted, split and sampled by.
fn held(engine: &str, lines: &[String], columns: &[ColumnDef], keys: &[[bool; 3]]) -> Vec<(usize, Hold)> {
    let mut out: Vec<(usize, Hold)> = Vec::new();
    for (i, [sorted, split, sampled]) in keys.iter().enumerate() {
        out.extend(sorted.then_some((i, Hold::Sorted)));
        out.extend(split.then_some((i, Hold::Split)));
        out.extend(sampled.then_some((i, Hold::Sampled)));
    }
    let mut hold = |text: &str, by: &Hold| {
        let its = |i: &usize| clickhouse::names(text, &columns[*i].name);
        for i in (0..columns.len()).filter(its) {
            if !out.contains(&(i, by.clone())) {
                out.push((i, by.clone()));
            }
        }
    };
    let said = clauses(engine);
    let engine = said.get("ENGINE").map_or("", String::as_str);
    hold(engine.split_once('(').map_or("", |(_, inside)| inside), &Hold::Engine);
    hold(said.get("TTL").map_or("", String::as_str), &Hold::Ttl);
    let mut projection = None;
    let inside = lines.iter().skip_while(|l| *l != "(").skip(1).take_while(|l| *l != ")");
    for line in inside {
        let all = with_depth(line.trim());
        let line = line.trim();
        let Some((first, _)) = all.first() else { continue };
        if first.kind == Kind::Quoted {
            // One of its own: `c String TTL seen_at + toIntervalDay(1)`.
            let ttl = all.iter().find(|(t, depth)| *depth == 0 && is(line, t, "TTL"));
            hold(ttl.map_or("", |(t, _)| &line[t.range.end..]), &Hold::Ttl);
            continue;
        }
        // Over several lines, until the next one that says what it is.
        if ["INDEX", "CONSTRAINT"].iter().any(|word| is(line, first, word)) {
            projection = None;
        } else if is(line, first, "PROJECTION") {
            projection = all.get(1).map(|(t, _)| (unquoted(&line[t.range.clone()]), t.range.end));
            if let Some((name, from)) = &projection {
                hold(&line[*from..], &Hold::Projection(name.clone()));
            }
        } else if let Some((name, _)) = &projection {
            hold(line, &Hold::Projection(name.clone()));
        }
    }
    out
}

/// `(a, b)` without its brackets, when they're around all of it.
fn bare(text: &str) -> &str {
    let all = with_depth(text);
    let around = all.len() > 1
        && text.starts_with('(')
        && text.ends_with(')')
        && all[1..all.len() - 1].iter().all(|(_, depth)| *depth > 0);
    if around { text[1..text.len() - 1].trim() } else { text }
}

async fn structure(server: &Server, table: &TableRef) -> Result<Structure, Failure> {
    let database = database_of(server, table);
    let at = [database, table.name.as_str()];
    let create = format!("SHOW CREATE TABLE {} FORMAT TSVRaw", D.qualified(table));
    let plain = !table.name.contains(['`', '\\', '\'']);
    let marked = [if plain { table.name.as_str() } else { "" }];
    let (columns, home, create, readers, undrop) = tokio::join!(
        ask(server, COLUMNS, &at),
        home(server, database, &table.name),
        ask(server, &create, &[]),
        ask(server, READERS, &marked),
        keeps_deleted(server)
    );
    let (mut keys, mut defs) = (Vec::new(), Vec::new());
    for mut row in columns? {
        keys.push([5, 6, 7].map(|i| row.number(i) == Some(1)));
        defs.push(column_def(row));
    }
    let columns: Vec<ColumnDef> = defs;
    let (own, kept) = home?.ok_or_else(|| no_such(table))?;
    if columns.is_empty() {
        return Err(no_such(table));
    }
    let lines: Vec<String> = create?
        .into_iter()
        .map(|mut row| row.0.pop().flatten().map(String::from).unwrap_or_default())
        .collect();
    let target = (own.engine == "MaterializedView").then(|| target(&own.create, database)).flatten();
    let label = |of: &(String, String)| label(of, database);
    let held = if table.is_view { Vec::new() } else { held(&own.engine_full, &lines, &columns, &keys) };
    let mut storage = storage(&own, kept.as_ref(), target, &columns, held);
    let engine = clauses(&kept.as_ref().unwrap_or(&own).engine_full).remove("ENGINE").unwrap_or_default();
    let bytes = own.bytes.or(kept.as_ref().and_then(|kept| kept.bytes));
    let engine = if engine.is_empty() { own.engine.clone() } else { engine };
    let size = bytes.map(|bytes| format!("{} on disk", size(bytes)));
    let dictionary = own.engine == "Dictionary";
    let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
    let mut views: Vec<Dependent> = Vec::new();
    let mut fillers: Vec<Filler> = Vec::new();
    for mut row in readers? {
        let (there, view, engine, query, made) =
            (row.text(0), row.text(1), row.text(2), row.text(3), row.text(4));
        let label = label(&(there.clone(), view.clone()));
        let into = target_of(&made, &there);
        if let Some((_, columns)) =
            into.as_ref().filter(|((there, name), _)| there == database && *name == table.name)
        {
            let name = format!("{}.{}", D.quote(&there), D.quote(&view));
            fillers.push(Filler { name, label: label.clone(), columns: columns.clone() });
        }
        if clickhouse::reads_table(&query, database, &table.name) {
            let (uses, _) = clickhouse::reads(&query, database, &table.name, &names);
            let into = into.map(|(into, _)| self::label(&into, database));
            let view = dependent(&there, &view, label, engine == "MaterializedView");
            views.push(Dependent { uses, definition: query, into, ..view });
        }
    }
    if let Some(storage) = &mut storage {
        if !fillers.is_empty() {
            let from: Vec<&str> = fillers.iter().map(|f| f.label.as_str()).collect();
            storage.facts.push(("Filled by", from.join(", ")));
        }
        storage.filled_by = fillers;
        storage.needed_by = own.needed_by.iter().map(label).collect();
        storage.undrop = match own.home.as_str() {
            "Atomic" => undrop,
            "Shared" => Some(CLOUD_KEEPS),
            _ => None,
        };
        storage.undrop = storage.undrop.filter(|_| own.in_parts());
    }
    // And those whose query isn't this login's to see.
    for (there, name) in &own.feeds {
        let label = label(&(there.clone(), name.clone()));
        if !views.iter().any(|v| v.label == label) {
            views.push(dependent(there, name, label, true));
        }
    }
    let mut s = Structure {
        columns,
        source: "from SHOW CREATE TABLE",
        server: "ClickHouse",
        is_view: table.is_view,
        details: if dictionary || (table.is_view && !own.engine.starts_with("Mat")) {
            Vec::new()
        } else {
            size.into_iter().chain([engine]).collect()
        },
        storage,
        dictionary,
        views,
        ..Structure::default()
    };
    let mut ddl = Ddl::default();
    // The columns, and what's with them, are in brackets on lines of their own, each four spaces
    // in. A constraint's or an index's is one line, however long.
    let mut inside = false;
    for line in &lines {
        let item = match line.as_str() {
            "(" => {
                inside = true;
                None
            }
            ")" => {
                inside = false;
                None
            }
            line => line
                .strip_prefix("    ")
                .filter(|l| inside && !l.starts_with(' '))
                .and_then(|l| item(l.trim_end_matches(','), &mut s)),
        };
        ddl.add(line, item.as_slice());
    }
    (s.ddl, s.lines) = ddl.finish();
    s.ddl.push(';');
    Ok(s)
}

fn column_def(mut row: Told) -> ColumnDef {
    let (name, type_name, kind) = (row.text(0), row.text(1), row.text(2));
    let default = row.maybe(3);
    let (default, automatic) = match kind.as_str() {
        "MATERIALIZED" | "ALIAS" => (None, Some("generated")),
        "EPHEMERAL" => (Some("EPHEMERAL".to_owned()), None),
        _ => (default, None),
    };
    ColumnDef {
        nullable: nullable(&type_name),
        name,
        type_name,
        // Its key isn't one: two rows can have the same.
        primary_key: false,
        default,
        automatic,
        comment: row.maybe(4),
    }
}

/// Whether a value of the type can be missing.
fn nullable(type_name: &str) -> bool {
    let inner = type_name.strip_prefix("LowCardinality(").unwrap_or(type_name);
    inner.starts_with("Nullable(") || inner.starts_with("Variant(") || inner.starts_with("Dynamic")
}

fn dependent(database: &str, name: &str, label: String, materialized: bool) -> Dependent {
    Dependent {
        name: format!("{}.{}", D.quote(database), D.quote(name)),
        label,
        uses: Vec::new(),
        definition: String::new(),
        materialized,
        into: None,
    }
}

/// A table's name as it's shown beside one in `database`.
fn label((there, name): &(String, String), database: &str) -> String {
    if there == database { name.clone() } else { format!("{there}.{name}") }
}

/// What a line among the columns defines, which is added to the structure when it's an index or a
/// constraint.
fn item(line: &str, s: &mut Structure) -> Option<Item> {
    let all = with_depth(line);
    let text = |t: &Token| &line[t.range.clone()];
    let first = &all.first()?.0;
    if first.kind == Kind::Quoted {
        let name = unquoted(text(first));
        return s.columns.iter().position(|c| c.name == name).map(Item::Column);
    }
    let name = unquoted(text(&all.get(1)?.0));
    let after = |word: &str| {
        all[2..].iter().find(|(t, depth)| *depth == 0 && is(line, t, word)).map(|(t, _)| t.range.clone())
    };
    if is(line, first, "INDEX") {
        let kind = after("TYPE")?;
        let end = after("GRANULARITY").map_or(line.len(), |g| g.start);
        let expression = bare(line[all[1].0.range.end..kind.start].trim()).to_owned();
        let covers = split(&expression)
            .iter()
            .filter_map(|term| s.columns.iter().find(|c| *term == c.name || *term == D.quote(&c.name)))
            .map(|c| c.name.clone())
            .collect();
        s.indexes.push(Index {
            name,
            columns: expression,
            covers,
            unique: false,
            kind: IndexKind::Index,
            method: Some(line[kind.end..end].trim().to_owned()),
            definition: None,
            condition: None,
        });
        return Some(Item::Index(s.indexes.len() - 1));
    }
    if is(line, first, "CONSTRAINT") {
        // `ASSUME` is a promise made to the server, not something it checks.
        let check = after("CHECK")?;
        s.checks.push(Check {
            name: Some(name),
            expression: line[check.end..].trim().to_owned(),
            column: None,
            in_column: false,
        });
        return Some(Item::Check(s.checks.len() - 1));
    }
    None
}

// ---- Functions ---------------------------------------------------------------------

/// Those someone made. They're the server's, not one database's.
const FUNCTIONS: &str = "SELECT name FROM system.functions WHERE origin <> 'System' ORDER BY name";
const FUNCTION: &str = "\
    SELECT create_query, toString(origin), description FROM system.functions \
    WHERE name = {p1:String} AND origin <> 'System'";

fn function(name: String) -> Object {
    Object {
        kind: Sort::Function,
        schema: String::new(),
        label: name.clone(),
        name,
        overload: None,
        oid: None,
        for_triggers: false,
    }
}

async fn routine(server: &Server, object: &Object) -> Result<Routine, Failure> {
    let row = ask(server, FUNCTION, &[&object.name]).await?.into_iter().next();
    let mut row = row.ok_or_else(|| gone(object))?;
    let (create, origin, about) = (row.maybe(0), row.text(1), row.maybe(2));
    let args: Vec<Argument> = create
        .as_deref()
        .map(arguments)
        .unwrap_or_default()
        .into_iter()
        .map(|name| Argument { name, type_name: String::new(), mode: "IN", default: None })
        .collect();
    let written = match origin.as_str() {
        "SQLUserDefined" => "SQL",
        "ExecutableUserDefined" => "a program on the server",
        _ => "WebAssembly",
    };
    let mut facts = vec![("Written in", written.to_owned())];
    facts.extend(about.map(|about| ("Comment", about)));
    let definition = create
        .map(|create| format!("{};", create.replacen("CREATE FUNCTION ", "CREATE OR REPLACE FUNCTION ", 1)));
    Ok(Routine {
        language: None,
        volatility: None,
        call: Some(clickhouse_call(object, &args)),
        // Not said: it goes by what it's given.
        returns: Returns::Nothing,
        args,
        facts,
        used_by: Vec::new(),
        open_sql: definition.as_ref().map(|sql| format!("{sql}\n")),
        definition,
        source: "from system.functions",
    })
}

/// `CREATE FUNCTION f AS (x, y) -> x + y`: `x` and `y`.
fn arguments(create: &str) -> Vec<String> {
    let all = parts(create);
    let text = |t: &Token| &create[t.range.clone()];
    let from = all.iter().position(|t| is(create, t, "AS")).map_or(all.len(), |at| at + 1);
    all[from..]
        .iter()
        .take_while(|t| !text(t).starts_with('-'))
        .filter(|t| matches!(t.kind, Kind::Word | Kind::Keyword | Kind::Quoted))
        .map(|t| unquoted(text(t)))
        .collect()
}

// ---- Many tables at once -----------------------------------------------------------

const CARDS: &str = "\
    SELECT database, table, name, type FROM system.columns \
    WHERE has(JSONExtract({p1:String}, 'Array(Tuple(String, String))'), (database, table)) \
    ORDER BY database, table, position";

/// Nothing points at anything here, and nothing's a key of its own.
async fn card_columns(server: &Server, tables: &[TableRef]) -> Result<CardColumns, Failure> {
    let wanted: Vec<(&str, &str)> =
        tables.iter().map(|t| (database_of(server, t), t.name.as_str())).collect();
    let mut out = CardColumns::new();
    let json = serde_json::to_string(&wanted).unwrap_or_default();
    for mut row in ask(server, CARDS, &[&json]).await? {
        let its = (row.text(0), row.text(1));
        let card = CardColumn {
            name: row.text(2),
            type_name: D.type_label(&row.text(3)),
            key: false,
            foreign: false,
        };
        for (at, _) in wanted.iter().enumerate().filter(|(_, (d, t))| *d == its.0 && *t == its.1) {
            out.entry(at).or_default().push(card.clone());
        }
    }
    Ok(out)
}

const ALL_COLUMNS: &str = "\
    SELECT database, table, name, type FROM system.columns \
    WHERE database = currentDatabase() AND NOT startsWith(table, '.inner') ORDER BY table, position";

const ALL_ENGINES: &str = "\
    SELECT database, name, engine_full FROM system.tables \
    WHERE database = currentDatabase() AND engine_full <> '' AND NOT startsWith(name, '.inner') ORDER BY name";

async fn every_column(server: &Server) -> Result<EveryColumn, Failure> {
    let mut all = EveryColumn::new();
    for mut row in ask(server, ALL_COLUMNS, &[]).await? {
        let table = (Some(row.text(0)), row.text(1));
        all.entry(table).or_default().push((row.text(2), row.text(3)));
    }
    Ok(all)
}

/// What it's sorted by comes with the columns: which filters are quick goes by it.
async fn schema_details(server: &Server) -> Result<Details, Failure> {
    let (columns, engines) = tokio::join!(ask(server, ALL_COLUMNS, &[]), ask(server, ALL_ENGINES, &[]));
    let mut details = Details::default();
    for mut row in columns? {
        let line = format!("{} {}", D.identifier(&row.text(2)), short_enums(&row.text(3)));
        details.add((row.text(0), row.text(1)), line);
    }
    for mut row in engines? {
        let table = (row.text(0), row.text(1));
        let said = clauses(&row.text(2));
        let mut add = |line: String| details.add(table.clone(), line);
        for (clause, before) in [
            ("ENGINE", "engine"),
            ("ORDER", "sorted by"),
            ("PRIMARY", "index on"),
            ("PARTITION", "partitioned by"),
        ] {
            if let Some(what) =
                said.get(clause).map(|what| bare(what)).filter(|w| !w.is_empty() && *w != "tuple()")
            {
                add(format!("{before} {what}"));
            }
        }
    }
    Ok(details)
}

/// Every table, view and dictionary as the server writes it, put into one short mark, whichever
/// order they come in.
const SCHEMA_MARK: &str = "\
    SELECT concat(toString(count()), '-', toString(sum(sipHash64(name, create_table_query)))) \
    FROM system.tables WHERE database = currentDatabase()";

#[cfg(test)]
mod tests {
    use super::*;

    const ENGINE: &str = "ReplacingMergeTree(`a b`) PARTITION BY (toYYYYMM(ts), id % 2) PRIMARY KEY id \
                          ORDER BY (id, toDate(ts), `TTL`) SAMPLE BY id TTL ts + toIntervalYear(2) \
                          SETTINGS index_granularity = 1024, x = 'ORDER BY z'";

    #[test]
    fn an_engine_is_read_a_clause_at_a_time() {
        let said = clauses(ENGINE);
        assert_eq!(said["ENGINE"], "ReplacingMergeTree(`a b`)");
        assert_eq!(said["PARTITION"], "(toYYYYMM(ts), id % 2)");
        assert_eq!(said["PRIMARY"], "id");
        assert_eq!(said["ORDER"], "(id, toDate(ts), `TTL`)");
        assert_eq!(said["TTL"], "ts + toIntervalYear(2)");
        assert_eq!(said["SETTINGS"], "index_granularity = 1024, x = 'ORDER BY z'");
        assert_eq!(clauses("Log"), HashMap::from([("ENGINE", "Log".to_owned())]));
        assert_eq!(clauses("")["ENGINE"], "");
        assert_eq!(
            (bare("(a, b)"), bare("(a), (b)"), bare("f(a)"), bare("()")),
            ("a, b", "(a), (b)", "f(a)", "")
        );
    }

    #[test]
    fn a_sorting_key_is_split_where_its_terms_are() {
        assert_eq!(split("id, toDate(ts, 'a,b'), `x\\`,y`"), ["id", "toDate(ts, 'a,b')", "`x\\`,y`"]);
        assert_eq!(split(""), [""; 0]);
    }

    /// Only what can be read, and goes the way it's kept, is what pages are asked for in.
    #[test]
    fn rows_are_asked_for_in_their_own_order_only_when_all_of_it_can_be_read() {
        let columns = ["id", "ts", "x`y"].map(|name| column(name.to_owned(), "String".to_owned(), false));
        let kept = |key: &str, full: &str| Its {
            sorting_key: key.to_owned(),
            engine_full: full.to_owned(),
            ..Its::default()
        };
        let own = |key: &str, full: &str| order(&kept(key, full), &columns);
        assert_eq!(own("id, toDate(ts), `x\\`y`", ""), ["id", "toDate(ts)", "`x\\`y`"]);
        assert_eq!(own("id, ts", "MergeTree ORDER BY (id, ts) SETTINGS x = 'DESC'"), ["id", "ts"]);
        for (key, full) in [
            ("id, price", ""),
            ("toDate(at)", ""),
            ("id, ts", "MergeTree ORDER BY tuple(id, ts DESC)"),
            ("", ""),
        ] {
            assert_eq!(own(key, full), [""; 0], "{key}");
        }
    }

    #[test]
    fn a_materialized_view_s_target_is_read_from_how_it_s_made() {
        let to = |create: &str| target(create, "here").map(|(d, t)| format!("{d}|{t}"));
        for (create, wanted) in [
            ("CREATE MATERIALIZED VIEW a.b TO c.d (`x` Int8) AS SELECT 1 AS x", Some("c|d")),
            ("CREATE MATERIALIZED VIEW a.b TO `c d`.`e.f` AS SELECT 1", Some("c d|e.f")),
            ("CREATE MATERIALIZED VIEW b TO d AS SELECT 1", Some("here|d")),
            (
                "CREATE MATERIALIZED VIEW a.b REFRESH EVERY 1 HOUR APPEND TO c.d (`x` Int8) AS SELECT 1",
                Some("c|d"),
            ),
            (
                "CREATE MATERIALIZED VIEW a.b (`to` Int8) ENGINE = MergeTree ORDER BY x AS SELECT 1 AS to",
                None,
            ),
            ("CREATE MATERIALIZED VIEW a.to (`x` Int8) ENGINE = Log AS SELECT 1", None),
            ("", None),
        ] {
            assert_eq!(to(create).as_deref(), wanted, "{create}");
        }
    }

    #[test]
    fn where_cloud_keeps_the_copies_isn_t_said() {
        const AT: &str = "'/clickhouse/tables/{uuid}/{shard}', '{replica}'";
        for (said, wanted) in [
            (format!("SharedMergeTree({AT}) ORDER BY id"), "SharedMergeTree ORDER BY id"),
            (
                format!("SharedReplacingMergeTree({AT}, v) PARTITION BY f(x) ORDER BY id"),
                "SharedReplacingMergeTree(v) PARTITION BY f(x) ORDER BY id",
            ),
            // One that someone wrote themselves says something.
            (
                format!("ReplicatedMergeTree({AT}) ORDER BY id"),
                &*format!("ReplicatedMergeTree({AT}) ORDER BY id"),
            ),
            (
                "SharedMergeTree('/mine', 'one') ORDER BY id".into(),
                "SharedMergeTree('/mine', 'one') ORDER BY id",
            ),
            ("MergeTree ORDER BY id".into(), "MergeTree ORDER BY id"),
            ("".into(), ""),
        ] {
            assert_eq!(own_words(said.clone()), wanted, "{said}");
        }
    }

    #[test]
    fn a_name_is_read_without_its_quotes() {
        for (written, name) in
            [("a", "a"), ("`a b`", "a b"), ("`a\\`b``c\\\\`", "a`b`c\\"), ("\"a`b\"", "a`b"), ("``", "")]
        {
            assert_eq!(unquoted(written), name, "{written}");
        }
    }

    #[test]
    fn a_function_s_arguments_are_read_from_how_it_s_made() {
        assert_eq!(arguments("CREATE FUNCTION f AS (x, `y z`) -> (x + (y * 2))"), ["x", "y z"]);
        assert_eq!(arguments("CREATE FUNCTION f AS x -> x"), ["x"]);
        assert_eq!(arguments("CREATE FUNCTION f AS () -> 1"), [""; 0]);
        assert_eq!(arguments(""), [""; 0]);
    }
}
