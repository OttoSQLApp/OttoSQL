//! Reading tables for the grid: the object list, a table's columns and key,
//! its row count, and pages of rows.
//!
//! Every value is fetched as text that the server itself formats (`::text` in
//! PostgreSQL, `CAST(... AS CHAR)` in MySQL), so any column type, including
//! arrays, JSON, intervals and custom enums, displays the way the database
//! prints it, and nothing above this module needs to know about types.

use std::time::Duration;

use super::bytes::Value;
use super::can::{Can, Want};
use super::catalog::{ColumnsAndKey, EveryColumn};
use super::check;
use super::clause::{self, RowsView};
pub use super::dialect::Dialect;
use super::dialect::{Reading, unwrapped};
use super::driver::{Counted, FirstPage, Opened, Width};
use super::stop::Stop;
use super::stored::Stored;
use super::{Failure, ReadOnly, Session};

/// Longest value fetched for display, in characters. One more is fetched so
/// a cut value can be recognised; see [`is_cut`].
pub const CELL_CHARS: usize = 1000;
/// Past this, a row count falls back to the server's estimate.
const COUNT_LIMIT: Duration = Duration::from_secs(3);

/// One row, every value as display text; `None` is SQL NULL.
pub type Row = Box<[Option<Box<str>>]>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TableRef {
    /// The schema (PostgreSQL) or database (MySQL, ClickHouse); `None` for SQLite.
    pub schema: Option<String>,
    pub name: String,
    pub is_view: bool,
}

#[derive(Clone, Debug)]
pub struct TableInfo {
    pub table: TableRef,
    /// "orders", or "billing.orders" outside the default schema.
    pub label: String,
    /// The server's cheap estimate, where it keeps one.
    pub estimated_rows: Option<u64>,
    /// A PostgreSQL materialized view, which `table.is_view` counts as a view.
    pub materialized: bool,
    /// A ClickHouse dictionary: it's read as a table is, and is listed apart.
    pub dictionary: bool,
    /// The table this is a partition of, which it's listed under. Only PostgreSQL's
    /// partitions are tables of their own.
    pub partition_of: Option<TableRef>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub type_name: String,
    pub numeric: bool,
    /// MySQL binary columns are fetched as hex, since they aren't text.
    pub(super) binary: bool,
    /// MariaDB's vector, which only VEC_ToText makes text.
    pub(super) vector: bool,
    /// Worked out by the database from the others, so no INSERT can give it a value.
    pub generated: bool,
    /// `SELECT *` leaves it out: MySQL's and MariaDB's INVISIBLE ones, and those that ClickHouse
    /// works out.
    pub not_in_star: bool,
    /// Numbered by the database, which doesn't just take a number of one's own for it.
    pub numbered: Option<Numbered>,
    /// Why a row that's there can't be given another value in it, when it can't.
    pub fixed: Option<Fixed>,
}

/// What ClickHouse uses a column for, so that it can't be changed in a row that's there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fixed {
    /// The table's rows are kept in the order of it.
    Sorted,
    /// It says which partition a row is in.
    Parted,
    /// The highest of it, among rows with the same key, is the one that's kept.
    Newest,
    /// It has two rows with the same key cancel each other out.
    Cancels,
    /// It holds how far a sum or a count has got, not a value.
    State,
}

impl Fixed {
    /// Why the column `name` can't be edited.
    pub fn why(self, name: &str) -> String {
        const AGAIN: &str = "Insert the row again with the new value, and delete this one.";
        match self {
            Fixed::Sorted => {
                format!("{name} is part of how this table is sorted, so ClickHouse can't change it. {AGAIN}")
            }
            Fixed::Parted => {
                format!("{name} decides which partition a row is in, so ClickHouse can't change it. {AGAIN}")
            }
            Fixed::Newest => format!(
                "{name} tells ClickHouse which of a row's versions to keep, so it can't be changed. Insert \
                 the row again with a higher one."
            ),
            Fixed::Cancels => format!(
                "{name} tells ClickHouse which rows cancel each other out, so it can't be changed. Insert a \
                 row that cancels this one."
            ),
            Fixed::State => {
                format!("{name} holds how far a calculation has got, which can't be typed in.")
            }
        }
    }
}

/// How a column the database numbers takes a number that's given to it, where that needs saying.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Numbered {
    /// MySQL and MariaDB's AUTO_INCREMENT: a 0 asks for the next number, as NULL does.
    ZeroIsNext,
    /// PostgreSQL's GENERATED ALWAYS AS IDENTITY: from an INSERT OVERRIDING SYSTEM VALUE only.
    Overriding,
}

impl Column {
    /// Whether it's read as hex, not text.
    pub fn is_binary(&self) -> bool {
        self.binary
    }
}

#[cfg(test)]
impl Column {
    /// The same, read as hex.
    pub(crate) fn in_bytes(self) -> Self {
        Column { binary: true, ..self }
    }

    /// A non-binary column, for tests elsewhere in the crate.
    pub(crate) fn for_tests(name: &str, type_name: &str, numeric: bool) -> Self {
        Column { numeric, ..column(name.into(), type_name.into(), false) }
    }
}

/// A column of the primary key (or SQLite's rowid).
#[derive(Clone, Debug, PartialEq)]
pub struct KeyColumn {
    pub name: String,
    pub type_name: String,
    pub numeric: bool,
}

/// A row's value in a column of its key, to find the row by.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeyPart {
    /// Which finds none: only SQLite has it in a key.
    Null,
    /// Its text, sent as that, which the database reads as the column's type.
    Text(String),
    /// The SQL that's the value itself: a number, bytes, or text that isn't UTF-8, on SQLite.
    /// Its column doesn't say which, so by their text (until 2026-12-25) the row found could be
    /// another: the text `ab` for the bytes of it, 0.3 for 0.1 + 0.2.
    Exact(String),
}

/// A row's key: a value for each of its columns.
pub type RowKey = Vec<KeyPart>;

impl KeyPart {
    /// As SQL to compare a column with. Text goes by `text`, which binds it or writes it.
    pub(super) fn sql(&self, text: impl FnOnce(&str) -> String) -> String {
        match self {
            KeyPart::Null => "NULL".to_owned(),
            KeyPart::Text(value) => text(value),
            KeyPart::Exact(sql) => sql.clone(),
        }
    }

    /// For people to tell the row by.
    pub fn shown(&self) -> &str {
        match self {
            KeyPart::Null => "NULL",
            KeyPart::Text(value) => value,
            KeyPart::Exact(sql) => {
                sql.strip_prefix("CAST(").and_then(|s| s.strip_suffix(" AS TEXT)")).unwrap_or(sql)
            }
        }
    }
}

/// An index's columns in its order, each with whether it goes from high to low. One that's an
/// expression has no name.
pub type IndexColumns = Vec<(String, bool)>;

#[derive(Clone, Debug)]
pub struct Shape {
    pub columns: Vec<Column>,
    /// The primary key, or SQLite's rowid: pages are read in its order, and
    /// edited rows are found by it. Empty for views and keyless tables.
    ///
    /// ClickHouse's own isn't one, as rows can share it. There it's a row's address, which is
    /// never another's: a value too long for a cell is read by it. It isn't what rows are in the
    /// order of ([`Self::order`]).
    pub key: Vec<KeyColumn>,
    /// What the table keeps its rows in the order of, as SQL: ClickHouse's sorting key. Rows come
    /// in it and always in the same places, for next to nothing. Empty on the others.
    pub order: Vec<String>,
    /// For a table without a key, columns no two of its rows are the same in, to keep each in its
    /// place from page to page: PostgreSQL's and DuckDB's own address of a row, or on MySQL and
    /// MariaDB those of a unique index. Empty for a view, and where there are none. Not to edit a
    /// row by: an address is another's once the row has gone.
    pub apart: Vec<String>,
    /// Its indexes, on MySQL, MariaDB and SQLite: which way the key goes in one decides
    /// whether a sort can be read from it.
    pub indexes: Vec<IndexColumns>,
    pub rows: u64,
    /// False when counting took too long and `rows` is the server's estimate.
    pub rows_exact: bool,
    /// How many it had when it was opened, counted or estimated, where either was known. `rows`
    /// follows a filter, and what's done for a table this big can't change from page to page.
    pub size: Option<u64>,
    /// Why rows can't be edited, when they can't.
    pub read_only: Option<String>,
    /// Its rows can go, but not by a DELETE: ClickHouse refuses one where a table keeps them a
    /// second time in another order, and is told to leave them out instead.
    pub no_delete: bool,
}

impl Shape {
    /// Its rows: as counted, or the server's estimate when that took too long.
    fn count(&mut self, counted: Option<u64>, estimate: Option<u64>) {
        self.rows_exact = counted.is_some();
        self.size = counted.or(estimate);
        self.rows = self.size.unwrap_or(0);
    }

    /// The key of a fetched row: its exact key values, which [`page`] appends
    /// after the displayed columns. (After those, SQLite's say what each value is: see
    /// [`Self::stored`].)
    pub fn row_key(&self, d: Dialect, row: &[Option<Box<str>>]) -> Option<RowKey> {
        let start = self.columns.len();
        let key = row.get(start..start + self.key.len())?;
        let part = |(i, value): (usize, &Option<Box<str>>)| {
            let Some(value) = value.as_deref().map(str::to_owned) else { return Some(KeyPart::Null) };
            Some(match d {
                Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => {
                    KeyPart::Text(value)
                }
                Dialect::Sqlite if self.letter(row, start + i)? == Stored::Text.letter() => {
                    KeyPart::Text(value)
                }
                Dialect::Sqlite => KeyPart::Exact(value),
            })
        };
        key.iter().enumerate().map(part).collect()
    }

    /// What a fetched row has in a column, to find it in another table; `None` for NULL, and
    /// for what was cut short.
    pub fn points_with(&self, d: Dialect, row: &[Option<Box<str>>], col: usize) -> Option<KeyPart> {
        let column = self.columns.get(col)?;
        if let Some(at) = self.key.iter().position(|k| k.name == column.name) {
            return self.row_key(d, row)?.into_iter().nth(at).filter(|part| *part != KeyPart::Null);
        }
        let text = row.get(col)?.as_deref().filter(|text| !is_cut(text))?;
        match self.stored(d, row, col) {
            None | Some(Stored::Text | Stored::Single(_)) => Some(KeyPart::Text(text.to_owned())),
            Some(stored) => stored.literal(text).map(KeyPart::Exact),
        }
    }
}

impl Session {
    pub fn dialect(&self) -> Dialect {
        self.driver().dialect()
    }

    /// What its database can do; what's offered, hidden or warned of follows it.
    pub fn can(&self) -> Can {
        self.driver().can()
    }

    /// The server's name, as messages and the AI give it: MariaDB's is its own.
    pub fn server(&self) -> &'static str {
        self.driver().server()
    }
}

/// True when a fetched value was cut at [`CELL_CHARS`].
pub fn is_cut(value: &str) -> bool {
    value.chars().nth(CELL_CHARS).is_some()
}

/// Tables and views the user can browse, default schema first.
pub async fn tables(session: &Session) -> Result<Vec<TableInfo>, Failure> {
    session.catalog().tables().await
}

/// The other databases on the server a window could be opened on: those the
/// user may connect to. SQLite's file is its one database.
pub async fn databases(session: &Session) -> Result<Vec<String>, Failure> {
    session.catalog().databases().await
}

/// A table's columns, without the row count, for autocomplete.
pub async fn columns(session: &Session, table: &TableRef) -> Result<Vec<Column>, Failure> {
    Ok(session.catalog().columns_and_key(table).await?.columns)
}

/// Every table's columns with their types, each table by its schema and name, for autocomplete.
pub async fn every_column(session: &Session) -> Result<EveryColumn, Failure> {
    session.catalog().every_column().await
}

/// A table's columns, key and row count.
pub async fn shape(session: &Session, table: &TableRef, estimate: Option<u64>) -> Result<Shape, Failure> {
    Ok(open(session, table, estimate, None).await?.0)
}

/// [`shape`], and the table's `first` rows in its own order where they came with it, which over
/// a network takes fewer trips than asking for them after (ISSUES-OTHERS.md, 16). Without them
/// they're to be asked for with [`page`], which says what's wrong if they can't be read.
pub async fn open(
    session: &Session,
    table: &TableRef,
    estimate: Option<u64>,
    first: Option<u64>,
) -> Result<(Shape, Option<Vec<Row>>), Failure> {
    let Some(opening) = session.driver().opening() else {
        let mut shape = unsized_shape(session, table, session.catalog().columns_and_key(table).await?);
        shape.count(recount(session, table).await?, estimate);
        return Ok((shape, None));
    };
    let mut opening = opening.await?;
    let mut shape = unsized_shape(session, table, opening.columns_and_key(table).await?);
    let page = first.map(|rows| {
        let (d, all) = (session.dialect(), RowsView::default());
        FirstPage {
            sql: page_sql_at(d, table, &shape, &all, &rows.to_string(), "0"),
            width: width(session, &shape),
            settings: as_stored(d, &shape, &all).map_or(&[], |how| how.settings),
        }
    });
    let count = count_sql(session.dialect(), table);
    let (page, count) = match opening.page_and_count(page, count, COUNT_LIMIT).await {
        Ok(Opened { page, count: Counted::Rows(n) }) => (page, Some(n.max(0) as u64)),
        Ok(Opened { page, count: Counted::TooLong }) => (page, None),
        Ok(Opened { page, count: Counted::Unknown }) => (page, recount(session, table).await?),
        Err(f) if f.broken => return Err(f),
        Err(_) => (None, recount(session, table).await?),
    };
    shape.count(count, estimate);
    Ok((shape, page))
}

/// A table's shape, before its rows are counted.
fn unsized_shape(session: &Session, table: &TableRef, read: ColumnsAndKey) -> Shape {
    let ColumnsAndKey { columns, key, order, apart, indexes, fixed, no_delete } = read;
    let key: Vec<KeyColumn> = key
        .into_iter()
        .map(|(name, type_name)| KeyColumn { numeric: is_numeric(&type_name), name, type_name })
        .collect();
    let read_only = if let Some(why) = session.refusal(Want::Rows) {
        Some(why.to_owned())
    } else if table.is_view {
        Some("Views can't be edited here yet.".to_owned())
    } else if fixed.is_some() {
        fixed
    } else if key.is_empty() {
        Some("This table has no primary key, so its rows can't be told apart safely for editing.".to_owned())
    } else if key.iter().any(|k| columns.iter().any(|c| c.name == k.name && c.binary)) {
        Some("This table's primary key is binary, which can't be edited here yet.".to_owned())
    } else {
        None
    };
    Shape {
        columns,
        key,
        order,
        apart,
        indexes,
        rows: 0,
        rows_exact: false,
        size: None,
        read_only,
        no_delete,
    }
}

/// Counts a table's rows, or those a filter leaves; `None` when that takes too
/// long, as it can for a large table.
pub async fn recount(session: &Session, table: &TableRef) -> Result<Option<u64>, Failure> {
    count_within_limit(session, table, "", &Stop::new()).await
}

/// [`recount`] of the rows a filter leaves.
pub async fn recount_filtered(
    reader: &ReadOnly,
    table: &TableRef,
    filter: &str,
) -> Result<Option<u64>, Failure> {
    count_rows(reader, table, filter, &Stop::new()).await
}

/// How many rows a filter leaves, which `stop` can end early. It takes a
/// [`ReadOnly`] as [`filtered_page`] does, for the same reason.
pub async fn count_rows(
    reader: &ReadOnly,
    table: &TableRef,
    filter: &str,
    stop: &Stop,
) -> Result<Option<u64>, Failure> {
    let session = reader.as_session();
    check::filter_text(filter, session.dialect())?;
    count_within_limit(session, table, filter, stop).await
}

/// A count given up on is stopped, not just left: it would run on, holding a connection.
async fn count_within_limit(
    session: &Session,
    table: &TableRef,
    filter: &str,
    stop: &Stop,
) -> Result<Option<u64>, Failure> {
    let counting = count(session, table, filter, stop);
    tokio::pin!(counting);
    match tokio::time::timeout(COUNT_LIMIT, &mut counting).await {
        Ok(counted) => counted.map(Some),
        Err(_) => {
            let _ = stop.ask().await;
            let _ = tokio::time::timeout(COUNT_LIMIT, counting).await;
            Ok(None)
        }
    }
}

/// Only [`recount`], with no filter, and [`count_rows`], on a [`ReadOnly`], come here.
async fn count(session: &Session, table: &TableRef, filter: &str, stop: &Stop) -> Result<u64, Failure> {
    let d = session.dialect();
    let mut sql = count_sql(d, table);
    if !filter.is_empty() {
        sql.push_str(&format!(" WHERE ({filter})"));
    }
    let reading = (!filter.is_empty()).then(|| d.begin_read_only());
    let n = session.driver().count(sql, stop, reading).await?;
    Ok(n.max(0) as u64)
}

fn count_sql(d: Dialect, table: &TableRef) -> String {
    format!("SELECT count(*) FROM {}", d.qualified(table))
}

/// A value too long for the grid, read whole by its row's key: its length in
/// characters, and the value, cut at `limit` characters when it's longer. `None`
/// is NULL; an error when the row is gone.
pub async fn full_value(
    session: &Session,
    table: &TableRef,
    shape: &Shape,
    key: &[KeyPart],
    col: usize,
    limit: usize,
) -> Result<(u64, Option<Value>), Failure> {
    let d = session.dialect();
    let (sql, values) = value_sql(d, table, shape, key, col, limit);
    let row = session.driver().value(sql, values, limit).await?;
    let (length, mut value) = row.ok_or_else(|| Failure::plain(d.row_not_there()))?;
    match d {
        Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => {
            value = value.map(|value| Value { form: d.column_form(&shape.columns[col]), ..value });
        }
        // Read with the value.
        Dialect::Sqlite => {}
    }
    Ok((length.unwrap_or(0).max(0) as u64, value))
}

pub async fn page(
    session: &Session,
    table: &TableRef,
    shape: &Shape,
    offset: u64,
    limit: u64,
    stop: Option<&Stop>,
) -> Result<Vec<Row>, Failure> {
    page_on(session, table, shape, &RowsView::default(), offset, limit, stop, None).await
}

/// A page narrowed or ordered by what's written in the Filters bar, by a person
/// or the AI. There's no way to run that on a [`Session`] that can write: it takes
/// a [`ReadOnly`], its own read-only transaction and [`check::filter_text`] (AI-11).
pub async fn filtered_page(
    reader: &ReadOnly,
    table: &TableRef,
    shape: &Shape,
    view: &RowsView,
    offset: u64,
    limit: u64,
    stop: Option<&Stop>,
) -> Result<Vec<Row>, Failure> {
    let session = reader.as_session();
    let d = session.dialect();
    check::filter_text(&view.filter, d)?;
    check::filter_text(&view.order, d)?;
    let reading = Reading { begin: d.begin_read_only(), settings: &[] };
    page_on(session, table, shape, view, offset, limit, stop, Some(reading)).await
}

#[allow(clippy::too_many_arguments)]
async fn page_on(
    session: &Session,
    table: &TableRef,
    shape: &Shape,
    view: &RowsView,
    offset: u64,
    limit: u64,
    stop: Option<&Stop>,
    reading: Option<Reading>,
) -> Result<Vec<Row>, Failure> {
    let sql = page_sql(session.dialect(), table, shape, view);
    // Which can only read, too.
    let reading = as_stored(session.dialect(), shape, view).or(reading);
    let (limit, offset) = (limit as i64, offset as i64);
    session.driver().page(sql, limit, offset, width(session, shape), stop, reading).await
}

fn width(session: &Session, shape: &Shape) -> Width {
    Width {
        columns: shape.columns.len(),
        key: shape.key.len(),
        says: session.dialect().says_stored(&shape.columns).is_some(),
    }
}

/// The SQL that reads one value by its row's key, as a cell shows it: its length in
/// characters, and its first `limit` characters. With what to bind, in order.
fn value_sql(
    d: Dialect,
    table: &TableRef,
    shape: &Shape,
    key: &[KeyPart],
    col: usize,
    limit: usize,
) -> (String, Vec<String>) {
    let value = d.whole_value(&shape.columns[col], limit);
    let mut params = Vec::new();
    let wheres: Vec<String> = shape
        .key
        .iter()
        .zip(key)
        .map(|(k, part)| {
            let part = part.sql(|text| {
                params.push(text.to_owned());
                d.parameter(params.len(), Some(&k.type_name))
            });
            format!("{} = {part}", d.quote(&k.name))
        })
        .collect();
    (format!("SELECT {value} FROM {} WHERE {}", d.qualified(table), wheres.join(" AND ")), params)
}

/// The SQL that reads a page: its last two parameters are the LIMIT and the OFFSET.
pub fn page_sql(d: Dialect, table: &TableRef, shape: &Shape, view: &RowsView) -> String {
    page_sql_at(d, table, shape, view, &d.parameter(1, None), &d.parameter(2, None))
}

/// [`page_sql`] with its LIMIT and OFFSET as they're given.
fn page_sql_at(
    d: Dialect,
    table: &TableRef,
    shape: &Shape,
    view: &RowsView,
    limit: &str,
    offset: &str,
) -> String {
    let mut columns: Vec<String> =
        shape.columns.iter().map(|c| d.column_preview(c, CELL_CHARS + 1)).collect();
    // A key column's exact value, never cut, so the row can be found again.
    columns.extend(shape.key.iter().map(|k| d.key_value(&k.name)));
    columns.extend(d.says_stored(&shape.columns));
    // Named apart from the table's columns. An ORDER BY's bare name means what's selected under
    // that name first, and PostgreSQL names `"id"::text` id, which sorts as text: 1, 10, 100, 11, 2.
    let columns: Vec<String> =
        columns.iter().enumerate().map(|(i, column)| format!("{column} AS ottosql_{i}")).collect();
    format!(
        "SELECT {} FROM {} LIMIT {limit} OFFSET {offset}",
        columns.join(", "),
        rows(d, table, shape, view)
    )
}

/// How its transaction has a page's rows come in the order they're stored in, where nothing in
/// its SQL gives them one: a table without a key, or a view, not sorted. Sorting those would
/// have a table of any size read whole before its first row.
pub(super) fn as_stored(d: Dialect, shape: &Shape, view: &RowsView) -> Option<Reading> {
    let ordered = match d {
        Dialect::Clickhouse => !shape.order.is_empty(),
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => !shape.key.is_empty(),
    };
    let in_no_order = !ordered && view.order.is_empty();
    in_no_order.then(|| d.as_stored(!shape.apart.is_empty())).flatten()
}

/// A table's rows as they're shown, after FROM: its name, the filter, the sort, then the key,
/// which breaks ties so no row repeats or goes missing between pages. It goes the way that lets
/// an index give the rows ([`key_falls`]).
///
/// Without a key, what sets its rows apart breaks ties ([`Shape::apart`]), or all they hold.
/// Not sorted, they come as they're stored ([`as_stored`], [`Dialect::without_indexes`]).
///
/// On ClickHouse a sort that goes the way the table's own order does ([`Shape::order`]) has the
/// rest of that after it, and nothing else breaks its ties: told to, the server read all of 20
/// million rows for page 33, in 5.8 s and not 8 ms (29 Dec 2026).
fn rows(d: Dialect, table: &TableRef, shape: &Shape, view: &RowsView) -> String {
    let from = d.qualified(table);
    let filter = if view.filter.is_empty() { String::new() } else { format!(" WHERE ({})", view.filter) };
    let few = d.most_by_all().is_none_or(|most| shape.size.is_some_and(|rows| rows <= most));
    let (sorts, filters) = (!view.order.is_empty(), !view.filter.is_empty());
    let mut hint = "";
    let mut all = Vec::new();
    let sorted = clause::order_terms(&view.order, d);
    let own = own_order(d, shape, &sorted);
    let apart: Vec<&str> = if own.is_some() {
        Vec::new()
    } else if !shape.key.is_empty() {
        shape.key.iter().map(|k| k.name.as_str()).collect()
    } else if !shape.apart.is_empty() {
        let ordered = sorts || filters && d.without_indexes().is_some();
        shape.apart.iter().filter(|_| ordered).map(String::as_str).collect()
    } else {
        if sorts && few {
            all = d.by_all(&from, &shape.columns);
        }
        // MATCH … AGAINST may need its index, and is refused without it.
        let needs_index = view.filter.to_ascii_lowercase().contains("match");
        if filters && !sorts && few && !table.is_view && !needs_index {
            hint = d.without_indexes().unwrap_or_default();
        }
        Vec::new()
    };
    let mut terms = Vec::new();
    if !view.order.is_empty() {
        terms.push(view.order.clone());
    }
    terms.extend(own.unwrap_or_default());
    let sorted_by = |name: &str| sorted.iter().flatten().any(|(column, _)| column.eq_ignore_ascii_case(name));
    terms.extend(apart.iter().filter(|name| !sorted_by(name)).map(|name| {
        let way = if key_falls(shape, &apart, &view.order, &sorted, name) { " DESC" } else { "" };
        format!("{from}.{}{way}", d.quote(name))
    }));
    terms.extend(all);
    let order = if terms.is_empty() { String::new() } else { format!(" ORDER BY {}", terms.join(", ")) };
    format!("{from}{hint}{filter}{order}")
}

/// What follows a sort by `sorted` that goes the way the table keeps its rows: the rest of that
/// order, from high to low if the sort is. All of it, for no sort. `None` where the sort goes
/// another way, or the table isn't one that's in an order of its own.
fn own_order(d: Dialect, shape: &Shape, sorted: &[Option<(String, bool)>]) -> Option<Vec<String>> {
    match d {
        // Which has a key only where its table has rows of its own.
        Dialect::Clickhouse if !shape.key.is_empty() => {}
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => {
            return None;
        }
    }
    let falls = sorted.first().is_some_and(|term| term.as_ref().is_some_and(|(_, falls)| *falls));
    let along = |(term, own): (&Option<(String, bool)>, &String)| {
        let named = |name: &str| own == name || *own == d.quote(name);
        term.as_ref().is_some_and(|(name, down)| named(name) && *down == falls)
    };
    if sorted.len() > shape.order.len() || !sorted.iter().zip(&shape.order).all(along) {
        return None;
    }
    let way = if falls { " DESC" } else { "" };
    Some(shape.order[sorted.len()..].iter().map(|term| format!("{term}{way}")).collect())
}

/// Whether `name`, one of the `key`'s columns, goes from high to low after a sort by `sorted`:
/// the terms of `order`. As an index with the sorted columns has it, read forwards or
/// backwards: MySQL and SQLite keep the key at the end of every index, and with it going the
/// other way they sort the whole table for each page (ISSUES-OTHERS.md, 15). With no such
/// index it goes as the sort does.
fn key_falls(
    shape: &Shape,
    key: &[&str],
    order: &str,
    sorted: &[Option<(String, bool)>],
    name: &str,
) -> bool {
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    // Where the sort starts in an index, whether it reads it backwards, and what's after it there.
    let along = |index: &'_ IndexColumns| {
        let (first, falls) = sorted.first()?.as_ref()?;
        let start = index.iter().position(|(column, _)| same(column, first))?;
        let backwards = index[start].1 != *falls;
        let end = start + sorted.len();
        let follows = index.get(start..end)?.iter().zip(sorted).all(|((column, down), term)| {
            term.as_ref().is_some_and(|(name, falls)| same(name, column) && (down != falls) == backwards)
        });
        let only_the_key = index[end..].iter().all(|(c, _)| key.iter().any(|k| same(k, c)));
        // Not named there, it's at the end, from low to high.
        let falls = index[end..].iter().any(|(column, down)| same(column, name) && *down) != backwards;
        (follows && only_the_key).then_some((start, falls))
    };
    // One that starts with the sort before one that needs a filter on what's before it.
    let best = shape.indexes.iter().filter_map(along).min_by_key(|(start, _)| *start);
    best.map_or_else(|| clause::falls(order), |(_, falls)| falls)
}

/// A table's rows as they're shown, every value whole as text, for export:
/// `limit` of them from `offset`, or all. After those, the numbers in the columns that round
/// them ([`Dialect::rounds`]), as they are.
pub(super) fn whole_sql(
    d: Dialect,
    table: &TableRef,
    shape: &Shape,
    view: &RowsView,
    offset: u64,
    limit: Option<u64>,
) -> String {
    let rounded = shape.columns.iter().filter(|c| d.rounds(c));
    let columns: Vec<String> = shape
        .columns
        .iter()
        .map(|c| d.column_text(c))
        .chain(rounded.map(|c| d.unrounded(c)))
        .enumerate()
        .map(|(i, column)| format!("{column} AS ottosql_{i}"))
        .collect();
    let mut sql = format!("SELECT {} FROM {}", columns.join(", "), rows(d, table, shape, view));
    match (limit, offset) {
        (Some(limit), offset) => sql.push_str(&format!(" LIMIT {limit} OFFSET {offset}")),
        // SQLite and MySQL only take an OFFSET after a LIMIT.
        (None, 0) => {}
        (None, offset) => sql.push_str(&format!(" {}", d.offset_without_limit(offset))),
    }
    sql
}

pub(super) fn column(name: String, type_name: String, binary: bool) -> Column {
    let numeric = is_numeric(&type_name);
    Column {
        name,
        type_name,
        numeric,
        binary,
        vector: false,
        generated: false,
        not_in_star: false,
        numbered: None,
        fixed: None,
    }
}

/// Number-like types, which the grid right-aligns.
pub(crate) fn is_numeric(type_name: &str) -> bool {
    const PREFIXES: [&str; 22] = [
        "int",
        "integer",
        "smallint",
        "bigint",
        "tinyint",
        "mediumint",
        "numeric",
        "decimal",
        "real",
        "double",
        "float",
        "money",
        "serial",
        "bigserial",
        "smallserial",
        // DuckDB's.
        "hugeint",
        "bignum",
        "utinyint",
        "usmallint",
        "uinteger",
        "ubigint",
        "uhugeint",
    ];
    /// ClickHouse's, by how many bits they have.
    #[rustfmt::skip]
    const WHOLE: [&str; 15] = [
        "Int8", "Int16", "Int32", "Int64", "Int128", "Int256", "UInt8", "UInt16", "UInt32", "UInt64",
        "UInt128", "UInt256", "Float32", "Float64", "BFloat16",
    ];
    let t = unwrapped(type_name);
    if WHOLE.contains(&t) {
        return true;
    }
    let t = t.to_ascii_lowercase();
    // Prefix plus a boundary, so "interval" and "point" don't count as int.
    PREFIXES.iter().any(|p| {
        t.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with(['(', ' ', '4', '8', '2']))
    })
}

/// Dates, times and timestamps, by type name: PostgreSQL's, MySQL's (and
/// its `year`) and SQLite's declared ones. Not intervals, ranges or arrays.
/// Whether a column holds plain text, where an empty string is a value of its
/// own. One with no type is SQLite's, and takes anything.
pub(crate) fn is_textual(type_name: &str) -> bool {
    const PREFIXES: [&str; 13] = [
        "char",
        "character",
        "varchar",
        "nchar",
        "nvarchar",
        "native character",
        "varying character",
        "text",
        "tinytext",
        "mediumtext",
        "longtext",
        "citext",
        "clob",
    ];
    let t = unwrapped(type_name);
    // ClickHouse's.
    if t == "String" || t.starts_with("FixedString(") {
        return true;
    }
    let t = t.to_ascii_lowercase();
    t.is_empty()
        || (!t.ends_with("[]")
            && PREFIXES.iter().any(|p| {
                t.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with(['(', ' ']))
            }))
}

pub(crate) fn is_temporal(type_name: &str) -> bool {
    const PREFIXES: [&str; 14] = [
        "date",
        "datetime",
        "time",
        "timetz",
        "timestamp",
        "timestamptz",
        "year",
        // DuckDB's, by how finely they tell the time.
        "time_ns",
        "timestamp_s",
        "timestamp_ms",
        "timestamp_ns",
        // ClickHouse's.
        "date32",
        "datetime64",
        "time64",
    ];
    let t = unwrapped(type_name).to_ascii_lowercase();
    !t.ends_with("[]")
        && PREFIXES
            .iter()
            .any(|p| t.strip_prefix(p).is_some_and(|rest| rest.is_empty() || rest.starts_with(['(', ' '])))
}

pub(super) fn is_mysql_binary(data_type: &str) -> bool {
    matches!(
        data_type.to_ascii_lowercase().as_str(),
        "binary"
            | "varbinary"
            | "tinyblob"
            | "blob"
            | "mediumblob"
            | "longblob"
            | "bit"
            | "geometry"
            | "point"
            | "linestring"
            | "polygon"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_types_are_recognised_without_false_friends() {
        for t in
            ["integer", "bigint", "numeric(10,2)", "double precision", "int(11)", "INTEGER", "int8", "float4"]
        {
            assert!(is_numeric(t), "{t}");
        }
        for t in ["interval", "point", "text", "timestamp with time zone", "character varying(255)", ""] {
            assert!(!is_numeric(t), "{t}");
        }
    }

    #[test]
    fn dates_and_times_are_recognised_without_false_friends() {
        for t in [
            "date",
            "timestamp(3) with time zone",
            "time without time zone",
            "timestamptz",
            "TIMETZ",
            "datetime(6)",
            "year",
            "DATETIME",
        ] {
            assert!(is_temporal(t), "{t}");
        }
        for t in
            ["interval", "daterange", "tsrange", "date[]", "timestamp with time zone[]", "text", "dated", ""]
        {
            assert!(!is_temporal(t), "{t}");
        }
    }

    #[test]
    fn postgres_types_are_labelled_by_their_short_names() {
        for (long, short) in [
            ("timestamp with time zone", "timestamptz"),
            ("timestamp(3) with time zone", "timestamptz(3)"),
            ("timestamp without time zone", "timestamp"),
            ("timestamp(0) without time zone", "timestamp(0)"),
            ("time with time zone", "timetz"),
            ("time without time zone", "time"),
            ("character varying(255)", "varchar(255)"),
            ("character varying", "varchar"),
            ("character(2)", "char(2)"),
            ("bit varying(8)", "varbit(8)"),
            ("timestamp with time zone[]", "timestamptz[]"),
            ("character varying(20)[][]", "varchar(20)[][]"),
            ("smallint", "int2"),
            ("integer", "int4"),
            ("bigint", "int8"),
            ("real", "float4"),
            ("double precision", "float8"),
            ("boolean", "bool"),
            ("integer[]", "int4[]"),
            // The driver's names, in query results, are these already.
            ("int4", "int4"),
            ("float8", "float8"),
            ("bpchar", "char"),
            // Kept: not a built-in long name.
            ("numeric(12,2)", "numeric(12,2)"),
            ("character_set", "character_set"),
            ("\"Mood\"", "\"Mood\""),
            ("interval", "interval"),
        ] {
            assert_eq!(Dialect::Postgres.type_label(long), short, "{long}");
        }
        // MySQL's and SQLite's are left as they are.
        assert_eq!(Dialect::Mysql.type_label("datetime(3)"), "datetime(3)");
        assert_eq!(Dialect::Sqlite.type_label("timestamp with time zone"), "timestamp with time zone");
    }

    #[test]
    fn identifiers_are_quoted_per_dialect() {
        let t = TableRef { schema: Some("sales".into()), name: "or\"ders".into(), is_view: false };
        assert_eq!(Dialect::Postgres.qualified(&t), "\"sales\".\"or\"\"ders\"");
        let t = TableRef { schema: Some("app".into()), name: "or`ders".into(), is_view: false };
        assert_eq!(Dialect::Mysql.qualified(&t), "`app`.`or``ders`");
        let t = TableRef { schema: None, name: "orders".into(), is_view: false };
        assert_eq!(Dialect::Sqlite.qualified(&t), "\"orders\"");
    }

    /// What gives each row its place in a table without a key: what sets it apart, or all it
    /// holds, once it's sorted. Not sorted, it comes as it's stored, and nothing is sorted for it.
    #[test]
    fn rows_without_a_key_keep_their_places() {
        let shape = |apart: &[&str], size: Option<u64>| Shape {
            columns: vec![
                column("n".into(), "int".into(), false),
                column("said".into(), "varchar(9)".into(), false),
                column("raw".into(), "blob".into(), true),
            ],
            key: Vec::new(),
            order: Vec::new(),
            apart: apart.iter().map(|&name| name.to_owned()).collect(),
            indexes: Vec::new(),
            rows: 7,
            rows_exact: true,
            size,
            read_only: None,
            no_delete: false,
        };
        let from = |d: Dialect, is_view: bool, shape: &Shape, filter: &str, order: &str| {
            let t = TableRef { schema: None, name: "t".into(), is_view };
            let view = RowsView { filter: filter.into(), order: order.into() };
            // A page and an export have the same rows in the same places.
            let page = page_sql(d, &t, shape, &view);
            let page = page.split_once(" FROM ").unwrap().1.split_once(" LIMIT ").unwrap().0.to_owned();
            let whole = whole_sql(d, &t, shape, &view, 0, None);
            assert_eq!(whole.split_once(" FROM ").unwrap().1, page, "{d:?}");
            page
        };
        let (pg, my, lite, duck) = (Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb);

        // By its address, where it has one.
        let addressed = shape(&["tableoid", "ctid"], None);
        assert_eq!(
            from(pg, false, &addressed, "n > 1", "n DESC"),
            r#""t" WHERE (n > 1) ORDER BY n DESC, "t"."tableoid" DESC, "t"."ctid" DESC"#
        );
        assert_eq!(from(duck, false, &shape(&["rowid"], None), "", "n"), r#""t" ORDER BY n, "t"."rowid""#);
        // By a unique index, but for what it's sorted by already. A filter alone has it too.
        let unique = shape(&["n", "said"], None);
        assert_eq!(from(my, false, &unique, "", "N"), "`t` ORDER BY N, `t`.`said`");
        assert_eq!(from(my, false, &unique, "n > 1", ""), "`t` WHERE (n > 1) ORDER BY `t`.`n`, `t`.`said`");
        // By all it holds.
        let nothing = shape(&[], Some(7));
        assert_eq!(from(pg, true, &nothing, "", "n"), r#""t" ORDER BY n, ROW("t".*)::text COLLATE "C""#);
        assert_eq!(
            from(my, false, &nothing, "n > 1", "n"),
            "`t` WHERE (n > 1) ORDER BY n, `t`.`n`, CAST(`t`.`said` AS BINARY), `t`.`raw`"
        );
        assert_eq!(
            from(lite, true, &nothing, "", "n"),
            r#""t" ORDER BY n, "t"."n" COLLATE BINARY, "t"."said" COLLATE BINARY, "t"."raw" COLLATE BINARY"#
        );
        assert_eq!(
            from(duck, true, &nothing, "", "n"),
            r#""t" ORDER BY n, "t"."n", encode("t"."said"), "t"."raw""#
        );

        // Not sorted, nothing sorts it: a table of any size would be read whole for its first row.
        for (d, shape) in [(pg, &addressed), (pg, &nothing), (my, &nothing), (duck, &nothing)] {
            for filter in ["", "n > 1"] {
                assert!(!from(d, false, shape, filter, "").contains("ORDER BY"), "{d:?}: {filter}");
            }
        }
        // MySQL reads a filtered table without its indexes: not a view, which has none to name.
        assert_eq!(from(my, false, &nothing, "n > 1", ""), "`t` USE INDEX () WHERE (n > 1)");
        assert_eq!(from(my, false, &nothing, "", ""), "`t`");
        assert_eq!(from(my, true, &nothing, "n > 1", ""), "`t` WHERE (n > 1)");
        // Nor where it has to have one.
        let search = "Match(said) AGAINST ('x' IN BOOLEAN MODE)";
        assert_eq!(from(my, false, &nothing, search, ""), format!("`t` WHERE ({search})"));

        // Neither, on MySQL, for more rows than it soon sorts, or for no one knows how many.
        for size in [Some(500_001), None] {
            let many = shape(&[], size);
            assert_eq!(from(my, false, &many, "n > 1", ""), "`t` WHERE (n > 1)");
            assert_eq!(from(my, false, &many, "", "n"), "`t` ORDER BY n");
            assert!(from(pg, true, &many, "", "n").contains("ROW("), "PostgreSQL's sort takes little longer");
        }
        // How many a filter leaves changes nothing.
        let filtered = Shape { rows: 900_000, ..shape(&[], Some(7)) };
        assert_eq!(from(my, false, &filtered, "n > 1", ""), "`t` USE INDEX () WHERE (n > 1)");
    }

    /// Where PostgreSQL has to be told to read rows as they're stored, and that it's still told
    /// it may only read (AI-11).
    #[test]
    fn rows_read_as_stored_are_only_read() {
        let mut shape = Shape {
            columns: vec![column("n".into(), "int".into(), false)],
            key: Vec::new(),
            order: Vec::new(),
            apart: vec!["tableoid".into(), "ctid".into()],
            indexes: Vec::new(),
            rows: 0,
            rows_exact: true,
            size: None,
            read_only: None,
            no_delete: false,
        };
        let sorted = RowsView { filter: String::new(), order: "n".into() };
        let filtered = RowsView { filter: "n > 1".into(), order: String::new() };
        let pg = Dialect::Postgres;
        let table = as_stored(pg, &shape, &filtered).unwrap();
        assert_eq!(
            table.begin,
            "BEGIN READ ONLY; SET LOCAL synchronize_seqscans = off; \
             SET LOCAL max_parallel_workers_per_gather = 0; SET LOCAL enable_indexscan = off"
        );
        assert_eq!(as_stored(pg, &shape, &RowsView::default()), Some(table));
        assert_eq!(as_stored(pg, &shape, &sorted), None, "a sort gives them an order");
        shape.apart.clear();
        let view = as_stored(pg, &shape, &filtered).unwrap();
        assert_eq!(
            view.begin,
            "BEGIN READ ONLY; SET LOCAL synchronize_seqscans = off; SET LOCAL parallel_tuple_cost = 1",
            "a view may need its tables' indexes, and many at once to add them up"
        );
        for how in [table, view] {
            assert!(how.begin.starts_with(&format!("{};", pg.begin_read_only())));
            let set: Vec<String> =
                how.settings.iter().map(|(name, value)| format!("; SET LOCAL {name} = {value}")).collect();
            assert_eq!(how.begin.strip_prefix(pg.begin_read_only()), Some(set.concat().as_str()));
        }
        for d in [Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb] {
            assert_eq!(as_stored(d, &shape, &filtered), None, "{d:?}");
        }
        shape.key.push(KeyColumn { name: "n".into(), type_name: "int".into(), numeric: true });
        assert_eq!(as_stored(pg, &shape, &filtered), None, "its key gives them an order");
    }

    /// What each database is sent to read a page, a table whole from an offset,
    /// and one value: binary and MySQL's vectors as text, the key whole.
    #[test]
    fn each_database_reads_values_as_text_its_own_way() {
        let vector = Column { vector: true, ..column("v".into(), "vector".into(), false) };
        let shape = Shape {
            columns: vec![
                column("id".into(), "int".into(), false),
                column("raw".into(), "blob".into(), true),
                vector,
            ],
            key: vec![KeyColumn { name: "id".into(), type_name: "int".into(), numeric: true }],
            order: Vec::new(),
            apart: Vec::new(),
            indexes: Vec::new(),
            rows: 0,
            rows_exact: true,
            size: None,
            read_only: None,
            no_delete: false,
        };
        let t = TableRef { schema: Some("app".into()), name: "files".into(), is_view: false };
        let view = RowsView { filter: String::new(), order: String::new() };
        let (pg, my, lite) = (Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite);

        assert_eq!(
            page_sql(pg, &t, &shape, &view),
            r#"SELECT left("id"::text, 1001) AS ottosql_0, left("raw"::text, 1001) AS ottosql_1, left("v"::text, 1001) AS ottosql_2, "id"::text AS ottosql_3 FROM "app"."files" ORDER BY "app"."files"."id" LIMIT $1 OFFSET $2"#
        );
        assert_eq!(
            page_sql(my, &t, &shape, &view),
            "SELECT LEFT(CAST(`id` AS CHAR CHARACTER SET utf8mb4), 1001) AS ottosql_0, CONCAT('0x', LEFT(HEX(`raw`), 1001)) AS ottosql_1, LEFT(VEC_ToText(`v`), 1001) AS ottosql_2, CAST(`id` AS CHAR CHARACTER SET utf8mb4) AS ottosql_3 FROM `app`.`files` ORDER BY `app`.`files`.`id` LIMIT ? OFFSET ?"
        );
        assert_eq!(
            page_sql(lite, &t, &shape, &view),
            r#"SELECT CASE typeof("id") WHEN 'blob' THEN substr('X''' || hex(substr("id", 1, 500)) || '''', 1, 1001) WHEN 'text' THEN CASE WHEN octet_length("id") > 4004 AND octet_length('a') = 1 THEN substr(CAST("id" AS BLOB), 1, 4004) ELSE "id" END ELSE "id" END AS ottosql_0, CASE typeof("raw") WHEN 'blob' THEN substr('X''' || hex(substr("raw", 1, 500)) || '''', 1, 1001) WHEN 'text' THEN CASE WHEN octet_length("raw") > 4004 AND octet_length('a') = 1 THEN substr(CAST("raw" AS BLOB), 1, 4004) ELSE "raw" END ELSE "raw" END AS ottosql_1, CASE typeof("v") WHEN 'blob' THEN substr('X''' || hex(substr("v", 1, 500)) || '''', 1, 1001) WHEN 'text' THEN CASE WHEN octet_length("v") > 4004 AND octet_length('a') = 1 THEN substr(CAST("v" AS BLOB), 1, 4004) ELSE "v" END ELSE "v" END AS ottosql_2, "id" AS ottosql_3, (substr(typeof("id"), 1, 1) || substr(typeof("raw"), 1, 1) || substr(typeof("v"), 1, 1)) AS ottosql_4 FROM "files" ORDER BY "files"."id" LIMIT ? OFFSET ?"#
        );

        // Whole, from an offset with no limit, which MySQL and SQLite only take after one.
        assert_eq!(
            whole_sql(pg, &t, &shape, &view, 40, None),
            r#"SELECT "id"::text AS ottosql_0, "raw"::text AS ottosql_1, "v"::text AS ottosql_2 FROM "app"."files" ORDER BY "app"."files"."id" OFFSET 40"#
        );
        assert_eq!(
            whole_sql(my, &t, &shape, &view, 40, None),
            "SELECT CAST(`id` AS CHAR CHARACTER SET utf8mb4) AS ottosql_0, CONCAT('0x', HEX(`raw`)) AS ottosql_1, VEC_ToText(`v`) AS ottosql_2 FROM `app`.`files` ORDER BY `app`.`files`.`id` LIMIT 18446744073709551615 OFFSET 40"
        );
        assert_eq!(
            whole_sql(lite, &t, &shape, &view, 40, None),
            r#"SELECT "id" AS ottosql_0, "raw" AS ottosql_1, "v" AS ottosql_2 FROM "files" ORDER BY "files"."id" LIMIT -1 OFFSET 40"#
        );
        for d in [pg, my, lite] {
            assert!(whole_sql(d, &t, &shape, &view, 40, Some(10)).ends_with(" LIMIT 10 OFFSET 40"));
            assert!(!whole_sql(d, &t, &shape, &view, 0, None).contains("OFFSET"));
        }

        // MySQL's FLOAT, which its text rounds, comes a second time, whole, after the rest.
        let price = Shape { columns: vec![column("f".into(), "float".into(), false)], ..shape.clone() };
        assert_eq!(
            page_sql(my, &t, &price, &view),
            "SELECT LEFT(CAST(`f` AS CHAR CHARACTER SET utf8mb4), 1001) AS ottosql_0, CAST(`id` AS CHAR CHARACTER SET utf8mb4) AS ottosql_1, CONCAT_WS(' ', IFNULL(CAST(`f` + 0e0 AS CHAR CHARACTER SET utf8mb4), '-')) AS ottosql_2 FROM `app`.`files` ORDER BY `app`.`files`.`id` LIMIT ? OFFSET ?"
        );
        assert_eq!(
            whole_sql(my, &t, &price, &view, 0, None),
            "SELECT CAST(`f` AS CHAR CHARACTER SET utf8mb4) AS ottosql_0, CAST(`f` + 0e0 AS CHAR CHARACTER SET utf8mb4) AS ottosql_1 FROM `app`.`files` ORDER BY `app`.`files`.`id`"
        );
        assert!(!page_sql(pg, &t, &price, &view).contains("0e0"));

        // One value, whole, by its key.
        let by_id = |d, col| {
            let (sql, params) = value_sql(d, &t, &shape, &[KeyPart::Text("7".into())], col, 5000);
            assert_eq!(params, ["7"]);
            sql
        };
        assert_eq!(
            by_id(pg, 1),
            r#"SELECT char_length("raw"::text)::int8, left("raw"::text, 5000) FROM "app"."files" WHERE "id" = CAST($1 AS int)"#
        );
        assert_eq!(
            by_id(my, 1),
            "SELECT 2 + 2 * LENGTH(`raw`), CONCAT('0x', HEX(LEFT(`raw`, 2500))) FROM `app`.`files` WHERE `id` = ?"
        );
        assert_eq!(
            by_id(my, 0),
            "SELECT CHAR_LENGTH(CAST(`id` AS CHAR CHARACTER SET utf8mb4)), LEFT(CAST(`id` AS CHAR CHARACTER SET utf8mb4), 5000) FROM `app`.`files` WHERE `id` = ?"
        );
        assert_eq!(
            by_id(my, 2),
            "SELECT CHAR_LENGTH(VEC_ToText(`v`)), LEFT(VEC_ToText(`v`), 5000) FROM `app`.`files` WHERE `id` = ?"
        );
        assert_eq!(
            by_id(lite, 1),
            r#"SELECT CASE typeof("raw") WHEN 'blob' THEN 3 + 2 * length("raw") ELSE length("raw") END, CASE typeof("raw") WHEN 'blob' THEN substr('X''' || hex(substr("raw", 1, 2500)) || '''', 1, 5000) WHEN 'text' THEN CASE WHEN octet_length("raw") > 20000 AND octet_length('a') = 1 THEN substr(CAST("raw" AS BLOB), 1, 20000) ELSE "raw" END ELSE "raw" END, typeof("raw"), octet_length("raw") FROM "files" WHERE "id" = ?"#
        );
        // SQLite's key is the value itself, but for text, which is bound.
        let (sql, params) = value_sql(lite, &t, &shape, &[KeyPart::Exact("X'AB'".into())], 0, 5000);
        assert!(sql.ends_with(r#" FROM "files" WHERE "id" = X'AB'"#), "{sql}");
        assert!(params.is_empty());
        // NULL is never found: there can be any number of rows with it.
        assert!(value_sql(lite, &t, &shape, &[KeyPart::Null], 0, 5000).0.ends_with(r#""id" = NULL"#));
    }

    #[test]
    fn page_sql_orders_by_key_and_casts_to_text() {
        let shape = Shape {
            columns: vec![
                column("id".into(), "integer".into(), false),
                column("email".into(), "text".into(), false),
            ],
            key: vec![KeyColumn { name: "id".into(), type_name: "integer".into(), numeric: true }],
            order: Vec::new(),
            apart: Vec::new(),
            indexes: Vec::new(),
            rows: 0,
            rows_exact: true,
            size: None,
            read_only: None,
            no_delete: false,
        };
        let t = TableRef { schema: Some("public".into()), name: "users".into(), is_view: false };
        let view = |filter: &str, order: &str| RowsView { filter: filter.into(), order: order.into() };
        assert_eq!(
            page_sql(Dialect::Postgres, &t, &shape, &view("", "")),
            "SELECT left(\"id\"::text, 1001) AS ottosql_0, left(\"email\"::text, 1001) AS ottosql_1, \
             \"id\"::text AS ottosql_2 \
             FROM \"public\".\"users\" ORDER BY \"public\".\"users\".\"id\" LIMIT $1 OFFSET $2"
        );

        // A sort goes first as written, with the key after it to break ties.
        let tail = |filter: &str, order: &str| {
            let sql = page_sql(Dialect::Postgres, &t, &shape, &view(filter, order));
            sql[sql.find("\"users\"").unwrap() + 7..].to_owned()
        };
        assert_eq!(
            tail("", "email DESC"),
            " ORDER BY email DESC, \"public\".\"users\".\"id\" DESC LIMIT $1 OFFSET $2"
        );
        // The key goes the way the sort does, whatever it's by.
        assert_eq!(tail("", "email"), " ORDER BY email, \"public\".\"users\".\"id\" LIMIT $1 OFFSET $2");
        assert_eq!(
            tail("", "lower(email) desc nulls last"),
            " ORDER BY lower(email) desc nulls last, \"public\".\"users\".\"id\" DESC LIMIT $1 OFFSET $2"
        );
        // Sorted by the key, it isn't named twice.
        assert_eq!(tail("", "id ASC"), " ORDER BY id ASC LIMIT $1 OFFSET $2");
        assert_eq!(tail("", "ID DESC NULLS LAST"), " ORDER BY ID DESC NULLS LAST LIMIT $1 OFFSET $2");
        // An expression might not hold the key, so it still breaks ties.
        assert_eq!(
            tail("", "lower(email)"),
            " ORDER BY lower(email), \"public\".\"users\".\"id\" LIMIT $1 OFFSET $2"
        );
        // A filter goes in brackets, so its OR can't undo what's around it.
        assert_eq!(
            tail("a = 1 OR b = 2", "email"),
            " WHERE (a = 1 OR b = 2) ORDER BY email, \"public\".\"users\".\"id\" LIMIT $1 OFFSET $2"
        );
    }

    /// The key goes the way an index with the sorted columns has it, read forwards or backwards
    /// (ISSUES-OTHERS.md, 15).
    #[test]
    fn the_key_after_a_sort_goes_as_the_index_has_it() {
        let named = |name: &str| KeyColumn { name: name.into(), type_name: "int".into(), numeric: true };
        let t = TableRef { schema: None, name: "t".into(), is_view: false };
        // The key's terms of the ORDER BY, `indexes` each written as in CREATE INDEX.
        let key = |key: &[&str], indexes: &[&str], order: &str| {
            let part = |part: &str| match part.trim().split_once(' ') {
                Some((name, _)) => (name.to_owned(), true),
                None => (part.trim().to_owned(), false),
            };
            let shape = Shape {
                columns: Vec::new(),
                key: key.iter().map(|k| named(k)).collect(),
                order: Vec::new(),
                apart: Vec::new(),
                indexes: indexes.iter().map(|i| i.split(',').map(part).collect()).collect(),
                rows: 0,
                rows_exact: true,
                size: None,
                read_only: None,
                no_delete: false,
            };
            let view = RowsView { filter: String::new(), order: order.into() };
            let sql = rows(Dialect::Mysql, &t, &shape, &view);
            sql.strip_prefix(&format!("`t` ORDER BY {order}, ")).unwrap().replace("`t`.", "").replace('`', "")
        };
        let id = &["id"][..];
        for (indexes, order, want) in [
            // No index to go by.
            (&[][..], "a DESC", "id DESC"),
            (&["b"], "a DESC", "id DESC"),
            (&["a"], "a DESC", "id DESC"),
            (&["a"], "a", "id"),
            // From high to low itself: the key is in it from low to high.
            (&["a DESC"], "a DESC", "id"),
            (&["a DESC"], "A desc", "id"),
            (&["a DESC"], "a", "id DESC"),
            // It says how the key goes.
            (&["a DESC, id DESC"], "a DESC", "id DESC"),
            (&["a DESC, id DESC"], "a", "id"),
            (&["a, id DESC"], "a DESC", "id"),
            // Two ways at once.
            (&["a, b DESC"], "a, b DESC", "id"),
            (&["a, b DESC"], "a DESC, b", "id DESC"),
            (&["a, b"], "a DESC, b DESC", "id DESC"),
            // After what a filter holds still.
            (&["kind, a DESC"], "a DESC", "id"),
            (&["kind, a DESC", "a"], "a DESC", "id DESC"),
            // Another column before the key: no use to this sort.
            (&["a, b", "a DESC"], "a DESC", "id"),
            (&["a DESC, b"], "a DESC", "id DESC"),
            // An expression isn't looked for among them.
            (&["", "a DESC"], "lower(a) DESC", "id DESC"),
        ] {
            assert_eq!(key(id, indexes, order), want, "{indexes:?} for {order}");
        }
        // A key of several columns, sorted by one of them or another.
        let two = &["org", "id"][..];
        assert_eq!(key(two, &["org, id"], "org DESC"), "id DESC");
        assert_eq!(key(two, &["org, id DESC"], "org DESC"), "id");
        assert_eq!(key(two, &["a"], "a DESC"), "org DESC, id DESC");
        assert_eq!(key(two, &["a DESC, org, id DESC"], "a DESC"), "org, id DESC");
    }

    #[test]
    fn a_table_with_no_key_has_only_its_sort() {
        let shape = Shape {
            columns: vec![column("email".into(), "text".into(), false)],
            key: Vec::new(),
            order: Vec::new(),
            apart: Vec::new(),
            indexes: Vec::new(),
            rows: 0,
            rows_exact: true,
            size: None,
            read_only: None,
            no_delete: false,
        };
        let t = TableRef { schema: None, name: "logs".into(), is_view: true };
        let plain = RowsView::default();
        assert!(page_sql(Dialect::Mysql, &t, &shape, &plain).ends_with("FROM `logs` LIMIT ? OFFSET ?"));
        let sorted = RowsView { filter: String::new(), order: "email ASC".into() };
        assert!(
            page_sql(Dialect::Mysql, &t, &shape, &sorted)
                .ends_with("FROM `logs` ORDER BY email ASC LIMIT ? OFFSET ?")
        );
    }

    #[test]
    fn text_columns_are_told_from_the_rest() {
        for t in [
            "text",
            "TEXT",
            "varchar(40)",
            "character varying",
            "character varying(20)",
            "char(2)",
            "longtext",
            "citext",
            "NVARCHAR(10)",
            "",
        ] {
            assert!(is_textual(t), "{t}");
        }
        for t in [
            "integer",
            "numeric(10,2)",
            "date",
            "timestamptz",
            "json",
            "jsonb",
            "uuid",
            "boolean",
            "bytea",
            "text[]",
            "enum('a','b')",
            "inet",
        ] {
            assert!(!is_textual(t), "{t}");
        }
    }

    #[test]
    fn cut_values_are_recognised() {
        assert!(!is_cut(&"x".repeat(CELL_CHARS)));
        assert!(is_cut(&"x".repeat(CELL_CHARS + 1)));
    }

    #[test]
    fn a_key_s_part_reads_as_its_value() {
        for (part, shown) in [
            (KeyPart::Null, "NULL"),
            (KeyPart::Text("CAST(1 AS TEXT)".into()), "CAST(1 AS TEXT)"),
            (KeyPart::Exact("7".into()), "7"),
            (KeyPart::Exact("X'AB'".into()), "X'AB'"),
            (KeyPart::Exact("CAST(X'E9' AS TEXT)".into()), "X'E9'"),
        ] {
            assert_eq!(part.shown(), shown);
        }
    }

    /// Only SQLite's says which of its values are text; one that doesn't isn't guessed.
    #[test]
    fn a_row_s_key_is_what_it_was_read_as() {
        let key = |name: &str| KeyColumn { name: name.into(), type_name: String::new(), numeric: false };
        let shape = Shape {
            columns: vec![Column::for_tests("t", "TEXT", false)],
            key: vec![key("a"), key("b"), key("c")],
            order: Vec::new(),
            apart: Vec::new(),
            indexes: Vec::new(),
            rows: 1,
            rows_exact: true,
            size: None,
            read_only: None,
            no_delete: false,
        };
        let row = |values: &[Option<&str>]| -> Vec<Option<Box<str>>> {
            values.iter().map(|v| v.map(Into::into)).collect()
        };
        let said = row(&[Some("x"), Some("1"), Some("1"), None, Some("titn")]);
        assert_eq!(
            shape.row_key(Dialect::Sqlite, &said).unwrap(),
            [KeyPart::Exact("1".into()), KeyPart::Text("1".into()), KeyPart::Null]
        );
        assert_eq!(shape.row_key(Dialect::Sqlite, &said[..4]), None);
        assert_eq!(shape.row_key(Dialect::Sqlite, &said[..3]), None, "a new row has no key");
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Duckdb] {
            let text = |v: &str| KeyPart::Text(v.into());
            assert_eq!(shape.row_key(d, &said[..4]).unwrap(), [text("1"), text("1"), KeyPart::Null]);
        }
    }
}
