//! Running SQL on an engine's connection, and reading what it gives as text.
//!
//! A person's query is prepared as it's written, so a mistake is told of their own
//! words, and then run inside one of ours that turns each column into text:
//! DuckDB itself prints every value, of any type, and their rows stay in their order
//! (tried on 4 million, 24 Dec 2026). What isn't a query, such as INSERT, EXPLAIN and
//! PRAGMA, runs as it is.
//!
//! On DuckDB any failure ends the transaction that's open, even a mistake in how a
//! statement's written, and it may be a person's, with their changes in it. So nothing
//! of ours that might fail is tried on their connection: it's worked out beforehand
//! ([`is_query`]), or tried on another ([`Conn::settled`]).
//!
//! DuckDB works on the thread that asks, so each piece of work has one of its own;
//! let go, by a time limit or a closed tab, it's stopped rather than left running.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use duckdb::arrow::array::{Array as _, AsArray as _};
use duckdb::arrow::datatypes::DataType;
use duckdb::arrow::record_batch::RecordBatch;
use duckdb::arrow::util::display::{ArrayFormatter, FormatOptions};
use duckdb::types::Value;
use duckdb::{InterruptHandle, Statement};
use futures_util::future::BoxFuture;

use super::count;
use super::engine::Conn;
use crate::db::Failure;
use crate::db::browse::CELL_CHARS;
use crate::db::dialect::Dialect;
use crate::db::driver::{Each, Target};
use crate::db::query::Outcome;
use crate::db::stop::{self, Stop};
use crate::db::stored::Whole;
use crate::editor::sql::{self, Kind, Token};

/// How often a query asked to stop is asked again: DuckDB forgets one that comes
/// before the query has started.
const ASK_AGAIN: Duration = Duration::from_millis(10);

/// Why something didn't work: DuckDB's own reason, or one of ours.
#[derive(Debug)]
pub(super) enum Trouble {
    DuckDb(Said),
    Ours(Failure),
}

/// What DuckDB says of something that didn't work.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Said {
    /// "Binder", "Constraint"…, as DuckDB sorts them.
    pub(super) kind: String,
    pub(super) message: String,
    /// A byte offset into the SQL it was given.
    pub(super) position: Option<usize>,
}

impl Said {
    /// Reads what a connection of ours gives as JSON (`errors_as_json`). Not everything
    /// comes that way, such as what the library itself says, and a tab may have turned it
    /// off: then it's the words as they are, without the copy of the SQL under them.
    fn read(words: &str) -> Self {
        #[derive(serde::Deserialize)]
        struct Json {
            exception_type: String,
            exception_message: String,
            position: Option<String>,
        }
        let json = words.find('{').and_then(|at| serde_json::from_str::<Json>(&words[at..]).ok());
        if let Some(json) = json {
            let kind = json.exception_type;
            return Self {
                // The way DuckDB puts it to people, which is what they'd look up.
                message: format!("{kind} Error: {}", json.exception_message.trim()),
                kind,
                position: json.position.and_then(|p| p.parse().ok()),
            };
        }
        let message = words.split("\n\nLINE ").next().unwrap_or(words).trim().to_owned();
        let kind = message.split_once(" Error: ").map_or("", |(kind, _)| kind).to_owned();
        Self { kind, message, position: None }
    }

    /// Whether other SQL could put it right: a mistake in it, a name that isn't there, a
    /// value that doesn't fit its type. Not a constraint, nor what isn't allowed here.
    pub(super) fn fixable(&self) -> bool {
        const FIXABLE: &[&str] = &[
            "Binder",
            "Catalog",
            "Conversion",
            "Divide by Zero",
            "Expression",
            "Invalid Type",
            "Mismatch Type",
            "Not implemented",
            "Out of Range",
            "Parameter Not Allowed",
            "Parser",
            "Syntax",
        ];
        FIXABLE.iter().any(|k| k.eq_ignore_ascii_case(&self.kind))
    }

    /// A name DuckDB can't place, as the file is called what one of its schemas is.
    fn ambiguous(&self) -> bool {
        self.kind == "Binder" && self.message.contains("Ambiguous reference to catalog or schema")
    }
}

impl From<duckdb::Error> for Trouble {
    fn from(e: duckdb::Error) -> Self {
        Trouble::DuckDb(Said::read(&e.to_string()))
    }
}

impl From<Failure> for Trouble {
    fn from(f: Failure) -> Self {
        Trouble::Ours(f)
    }
}

impl Trouble {
    #[cfg(test)]
    pub(super) fn message(&self) -> String {
        match self {
            Trouble::DuckDb(said) => said.message.clone(),
            Trouble::Ours(f) => f.message.clone(),
        }
    }

    pub(super) fn into_failure(self) -> Failure {
        match self {
            Trouble::Ours(f) => f,
            // It names the statement it made of ours, not the person's.
            Trouble::DuckDb(said) if said.message.contains("attached in read-only mode") => {
                Failure::plain("The file is open read-only, so nothing in it can be changed.")
            }
            Trouble::DuckDb(said) => Failure::plain(said.message),
        }
    }

    /// The same, of SQL that was written inside ours: `before` bytes of it came first,
    /// and its own is `len` long. A place in ours is no use to anybody.
    fn inside(self, before: usize, len: usize) -> Self {
        match self {
            Trouble::DuckDb(said) => {
                let position = said.position.and_then(|at| at.checked_sub(before)).filter(|at| *at < len);
                Trouble::DuckDb(Said { position, ..said })
            }
            ours => ours,
        }
    }

    fn without_place(self) -> Self {
        self.inside(usize::MAX, 0)
    }
}

// ---- Reading ------------------------------------------------------------------------

/// The one statement in `sql`, without the `;` and comments round it, as the app reads it.
/// DuckDB is asked too before it runs ([`Conn::prepare`]).
fn only(sql: &str) -> Result<&str, Trouble> {
    let mut found = sql::statements(sql, Dialect::Duckdb).into_iter();
    match (found.next(), found.next()) {
        (Some(one), None) => Ok(&sql[one]),
        (None, _) => Err(Failure::plain("There's nothing to run.").into()),
        (Some(_), Some(_)) => Err(several()),
    }
}

fn several() -> Trouble {
    Failure::plain("Only one statement can run at a time here.").into()
}

/// Whether a statement is a query, which can go inside another, by how it starts: each
/// of these can, whatever comes after, if DuckDB takes it alone (tried on 45 of them, 24
/// Dec 2026). Never found out by trying: see the top.
pub(super) fn is_query(one: &str) -> bool {
    const STARTS: &[&str] = &[
        "SELECT",
        "WITH",
        "FROM",
        "VALUES",
        "TABLE",
        "SHOW",
        "DESCRIBE",
        "DESC",
        "SUMMARIZE",
        "PIVOT",
        "PIVOT_WIDER",
        "UNPIVOT",
        "PIVOT_LONGER",
    ];
    // A WITH may lead to an INSERT.
    first_word(one).is_some_and(|w| STARTS.contains(&w.as_str())) && !sql::is_write(one, Dialect::Duckdb)
}

/// A statement's first word, in capitals, whatever brackets it's in.
fn first_word(one: &str) -> Option<String> {
    sql::tokens(one, Dialect::Duckdb)
        .into_iter()
        .find(|t| matches!(t.kind, Kind::Word | Kind::Keyword))
        .map(|t| one[t.range].to_ascii_uppercase())
}

/// Whether a statement is a COMMIT, or END, which is another word for it.
pub(super) fn commits(sql: &str) -> bool {
    only(sql).is_ok_and(|one| matches!(first_word(one).as_deref(), Some("COMMIT" | "END")))
}

/// The database every connection has for its temporary tables.
pub(super) const TEMPORARY: &str = "temp";

const BEFORE: &str = "SELECT CAST(COLUMNS(*) AS VARCHAR) FROM (\n";

/// `query` with every column as DuckDB prints it. On lines of its own, so a comment at
/// its end can't take the bracket.
fn as_text(query: &str) -> String {
    format!("{BEFORE}{query}\n)")
}

/// Whether `name.` starts a name somewhere in `sql`.
pub(super) fn starts_a_name(sql: &str, name: &str) -> bool {
    parts(sql).windows(2).any(|pair| {
        &sql[pair[1].range.clone()] == "."
            && as_name(&sql[pair[0].range.clone()], pair[0].kind)
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
    })
}

/// What's in `sql` but for its spaces and comments.
pub(super) fn parts(sql: &str) -> Vec<Token> {
    let all = sql::tokens(sql, Dialect::Duckdb).into_iter();
    all.filter(|t| !matches!(t.kind, Kind::Space | Kind::Comment)).collect()
}

/// The name a token is, without its quotes.
pub(super) fn as_name(text: &str, kind: Kind) -> Option<String> {
    match kind {
        Kind::Quoted => {
            let inner = text.strip_prefix('"').and_then(|t| t.strip_suffix('"')).unwrap_or(text);
            Some(inner.replace("\"\"", "\""))
        }
        Kind::Word | Kind::Keyword => Some(text.to_owned()),
        _ => None,
    }
}

/// `sql` with each table in `schema` named with its file too. In `sales.duckdb`,
/// `sales.orders` could be a table of the file's or of its schema `sales`, and DuckDB won't
/// choose; `sales.sales.orders` is only the one. `tables`: what that schema has, so nothing
/// else that's written `sales.something` is touched.
pub(super) fn named_in_full(sql: &str, file: &str, schema: &str, tables: &[String]) -> String {
    let d = Dialect::Duckdb;
    let all = parts(sql);
    let text = |at: usize| all.get(at).map_or("", |t| &sql[t.range.clone()]);
    let name = |at: usize| all.get(at).and_then(|t| as_name(text(at), t.kind));
    let is = |found: Option<String>, wanted: &str| found.is_some_and(|f| f.eq_ignore_ascii_case(wanted));
    let mut out = String::with_capacity(sql.len() + 16);
    let mut from = 0;
    for (at, token) in all.iter().enumerate() {
        let first = at == 0 || text(at - 1) != ".";
        if first && is(name(at), schema) && text(at + 1) == "." && tables.iter().any(|t| is(name(at + 2), t))
        {
            out.push_str(&sql[from..token.range.start]);
            out.push_str(&d.quote(file));
            out.push('.');
            from = token.range.start;
        }
    }
    out.push_str(&sql[from..]);
    out
}

/// What an Arrow type is called in DuckDB, for the few statements whose columns can't be
/// asked about first (CALL, PRAGMA, one with RETURNING).
fn type_name(t: &DataType) -> String {
    match t {
        DataType::Boolean => "BOOLEAN".to_owned(),
        DataType::Int8 => "TINYINT".to_owned(),
        DataType::Int16 => "SMALLINT".to_owned(),
        DataType::Int32 => "INTEGER".to_owned(),
        DataType::Int64 => "BIGINT".to_owned(),
        DataType::UInt8 => "UTINYINT".to_owned(),
        DataType::UInt16 => "USMALLINT".to_owned(),
        DataType::UInt32 => "UINTEGER".to_owned(),
        DataType::UInt64 => "UBIGINT".to_owned(),
        DataType::Float32 => "FLOAT".to_owned(),
        DataType::Float64 => "DOUBLE".to_owned(),
        DataType::Decimal128(precision, scale) => format!("DECIMAL({precision},{scale})"),
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "VARCHAR".to_owned(),
        DataType::Binary | DataType::LargeBinary | DataType::BinaryView => "BLOB".to_owned(),
        DataType::Date32 | DataType::Date64 => "DATE".to_owned(),
        DataType::Time32(_) | DataType::Time64(_) => "TIME".to_owned(),
        DataType::Timestamp(_, Some(_)) => "TIMESTAMPTZ".to_owned(),
        DataType::Timestamp(_, None) => "TIMESTAMP".to_owned(),
        DataType::Interval(_) => "INTERVAL".to_owned(),
        DataType::List(item) | DataType::LargeList(item) => format!("{}[]", type_name(item.data_type())),
        other => other.to_string(),
    }
}

impl Conn {
    /// `sql` made ready to run, by DuckDB's count one statement: given several, its library
    /// would run all but the last now ([`count`]).
    fn prepare(&self, sql: &str) -> Result<Statement<'_>, Trouble> {
        match count::statements(sql) {
            Some(0 | 1) => Ok(self.raw().prepare(sql)?),
            Some(_) => Err(several()),
            None => Err(Failure::plain("DuckDB couldn't be asked to read it.").into()),
        }
    }

    /// `sql`, ready to run, and what was made ready: its own words, or with a name
    /// DuckDB can't place written in full.
    pub(super) fn ready<'s>(&self, sql: &'s str) -> Result<(Statement<'_>, Cow<'s, str>), Trouble> {
        let sql = self.settled(sql);
        match self.prepare(&sql) {
            Ok(statement) => Ok((statement, sql)),
            // A place in what was put in full isn't one in what was written.
            Err(trouble) if matches!(sql, Cow::Owned(_)) => Err(trouble.without_place()),
            Err(trouble) => Err(trouble),
        }
    }

    /// `sql` as it's written, or [`named_in_full`] where DuckDB says a name in it could be
    /// a database's or a schema's: the file's own, or one of the two that are always beside
    /// it. It's asked on a connection aside: see the top.
    fn settled<'s>(&self, sql: &'s str) -> Cow<'s, str> {
        let file = self.engine().catalog();
        let doubtful: Vec<&str> =
            [file, "system", TEMPORARY].into_iter().filter(|name| starts_a_name(sql, name)).collect();
        if doubtful.is_empty() {
            return Cow::Borrowed(sql);
        }
        let named = || -> Option<String> {
            let aside = self.engine().connect().ok()?;
            let ambiguous =
                |sql: &str| matches!(aside.prepare(sql), Err(Trouble::DuckDb(said)) if said.ambiguous());
            if !ambiguous(sql) {
                return None;
            }
            let mut full = sql.to_owned();
            for schema in doubtful {
                let mut tables = aside.in_schema(file, schema).ok()?;
                if schema == TEMPORARY {
                    // `temp.t` may be a temporary table of this connection's: then it isn't
                    // for us to choose.
                    let own = self.in_schema(TEMPORARY, "main").ok()?;
                    tables.retain(|t| !own.iter().any(|o| o.eq_ignore_ascii_case(t)));
                }
                full = named_in_full(&full, file, schema, &tables);
            }
            // With another mistake in it, that's the one to be told of.
            (!ambiguous(&full)).then_some(full)
        };
        named().map_or(Cow::Borrowed(sql), Cow::Owned)
    }

    /// The tables and views in a schema of a database's.
    fn in_schema(&self, database: &str, schema: &str) -> Result<Vec<String>, duckdb::Error> {
        let mut asked = self.raw().prepare(
            "SELECT table_name FROM duckdb_tables() WHERE database_name = $1 AND schema_name = $2 \
             UNION SELECT view_name FROM duckdb_views() WHERE database_name = $1 AND schema_name = $2",
        )?;
        asked.query_map([database, schema], |row| row.get(0))?.collect()
    }

    pub(super) fn has_schema(&self, schema: &str) -> Result<bool, duckdb::Error> {
        let mut asked = self
            .raw()
            .prepare("SELECT 1 FROM duckdb_schemas() WHERE database_name = $1 AND schema_name = $2")?;
        asked.exists([self.engine().catalog(), schema])
    }

    /// A query's columns and their types, as DuckDB names them, without running it.
    pub(super) fn columns(&self, query: &str) -> Result<(Vec<String>, Vec<String>), Trouble> {
        let mut asked = self.prepare(&format!("DESCRIBE {query}"))?;
        let found = asked.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(found.collect::<Result<Vec<(String, String)>, duckdb::Error>>()?.into_iter().unzip())
    }

    /// SQL of the app's own, every column text already: each row to `each`, as they
    /// come. How many there were.
    pub(super) fn rows(
        &self,
        sql: &str,
        params: &[Value],
        each: &mut dyn FnMut(Vec<Option<String>>) -> Result<(), Failure>,
    ) -> Result<u64, Trouble> {
        let (mut statement, _) = self.ready(only(sql)?)?;
        let mut read = 0;
        for batch in statement.stream_arrow(duckdb::params_from_iter(params))? {
            let batch = batch?;
            for row in 0..batch.num_rows() {
                each((0..batch.num_columns()).map(|column| text(&batch, row, column)).collect())?;
                read += 1;
            }
        }
        Ok(read)
    }

    /// The same, all of them.
    pub(super) fn all(&self, sql: &str, params: &[Value]) -> Result<Vec<Vec<Option<String>>>, Trouble> {
        let mut rows = Vec::new();
        self.rows(sql, params, &mut |row| {
            rows.push(row);
            Ok(())
        })?;
        Ok(rows)
    }

    /// Does `work` in a transaction that can't change anything, let go of after: DuckDB
    /// refuses whatever would, on an engine opened for changes too.
    pub(super) fn reading<T>(&self, work: impl FnOnce(&Self) -> Result<T, Trouble>) -> Result<T, Trouble> {
        self.raw().execute_batch(Dialect::Duckdb.begin_read_only())?;
        let done = work(self);
        let _ = self.raw().execute_batch("ROLLBACK");
        done
    }

    /// A person's own statement, every value whole: an export's.
    pub(super) fn whole(
        &self,
        sql: &str,
        each: &mut dyn FnMut(Vec<Option<String>>) -> Result<(), Failure>,
    ) -> Result<u64, Trouble> {
        let one = only(sql)?;
        let (_, one) = self.ready(one)?;
        if explains(&one) {
            let mut lines = 0;
            for plan in self.all(&one, &[])? {
                for line in plan_lines(plan) {
                    each(vec![Some(line)])?;
                    lines += 1;
                }
            }
            return Ok(lines);
        }
        let runs = if is_query(&one) { Cow::Owned(as_text(&one)) } else { one };
        self.rows(&runs, &[], each)
    }

    /// A person's own statement: the first `keep` rows (all with `None`), long values
    /// cut as the grid's are, and how many there were. Where a mistake is, is said of
    /// `sql` as it's given.
    pub(super) fn run(&self, sql: &str, keep: Option<usize>) -> Result<Outcome, Trouble> {
        let written = only(sql)?;
        // How much of `sql` comes before it.
        let start = written.as_ptr() as usize - sql.as_ptr() as usize;
        let placed = |trouble: Trouble| match trouble {
            Trouble::DuckDb(said) => {
                Trouble::DuckDb(Said { position: said.position.map(|at| at + start), ..said })
            }
            ours => ours,
        };
        // As written, and first: what's wrong with it is said of these words.
        let (mut statement, one) = self.ready(written).map_err(placed)?;
        let as_written = matches!(one, Cow::Borrowed(_));
        let query = is_query(&one);
        let plan = explains(&one);
        let mut outcome = Outcome::default();
        if query {
            (outcome.columns, outcome.types) = self.columns(&one)?;
            statement = self.prepare(&as_text(&one))?;
        }
        let before = if query { BEFORE.len() } else { 0 };
        let failed = |e: duckdb::Error| {
            let trouble = Trouble::from(e).inside(before, one.len());
            if as_written { placed(trouble) } else { trouble.without_place() }
        };
        let batches = statement.stream_arrow([]).map_err(failed)?;
        if !query {
            let schema = batches.get_schema();
            outcome.columns = schema.fields().iter().map(|f| f.name().clone()).collect();
            outcome.types = schema.fields().iter().map(|f| type_name(f.data_type())).collect();
        }
        let cut = |v: String| v.chars().take(CELL_CHARS + 1).collect::<String>().into_boxed_str();
        for batch in batches {
            let batch = batch.map_err(failed)?;
            for row in 0..batch.num_rows() {
                let cells = (0..batch.num_columns()).map(|column| text(&batch, row, column));
                if plan {
                    for line in plan_lines(cells.collect()) {
                        outcome.total += 1;
                        if keep.is_none_or(|keep| outcome.rows.len() < keep) {
                            outcome.rows.push([Some(cut(line))].into());
                        }
                    }
                    continue;
                }
                outcome.total += 1;
                if keep.is_none_or(|keep| outcome.rows.len() < keep) {
                    outcome.rows.push(cells.map(|v| v.map(cut)).collect());
                }
            }
        }
        if plan {
            // The lines have no use for the name of the plan they're of.
            outcome.columns = vec!["QUERY PLAN".to_owned()];
            outcome.types = vec!["VARCHAR".to_owned()];
        }
        if !query && changes(&one) {
            // What a change gives is how many rows it changed, not rows.
            if outcome.columns == ["Count"] {
                let changed = outcome.rows.first().and_then(|row| row.first()?.as_deref()?.parse().ok());
                return Ok(Outcome { affected: changed.unwrap_or_default(), ..Outcome::default() });
            }
            // And of what's only done, such as BEGIN or DROP, a column with nothing in it.
            if outcome.columns == ["Success"] && outcome.total == 0 {
                return Ok(Outcome::default());
            }
        }
        Ok(outcome)
    }
}

/// Whether a statement that isn't a query is a change, or the like, which gives its count of
/// rows as a column, or whether it's done. The others (CALL, PRAGMA, EXPLAIN) give rows of their own.
fn changes(one: &str) -> bool {
    !matches!(first_word(one).as_deref(), Some("CALL" | "PRAGMA" | "EXPLAIN" | "EXECUTE"))
}

/// Whether a statement gives a plan: one row of what it's called and all its lines.
fn explains(one: &str) -> bool {
    first_word(one).as_deref() == Some("EXPLAIN")
}

/// A plan's lines, each to be a row of its own as PostgreSQL's are: in one value it would
/// be cut short, and show only its first.
fn plan_lines(plan: Vec<Option<String>>) -> Vec<String> {
    let drawn = plan.into_iter().next_back().flatten().unwrap_or_default();
    drawn.trim_end().lines().map(|line| line.trim_end().to_owned()).collect()
}

/// A value as text. What isn't text already is one of EXPLAIN's or PRAGMA's few.
fn text(batch: &RecordBatch, row: usize, column: usize) -> Option<String> {
    let values = batch.column(column);
    if values.is_null(row) {
        return None;
    }
    if values.data_type() == &DataType::Utf8 {
        return Some(values.as_string::<i32>().value(row).to_owned());
    }
    let options = FormatOptions::default();
    ArrayFormatter::try_new(values.as_ref(), &options).ok().map(|shown| shown.value(row).to_string())
}

// ---- One piece of work, and stopping it -------------------------------------------------

/// A connection's current piece of work, as whoever would stop it sees it.
pub(super) struct Working {
    handle: Arc<InterruptHandle>,
    /// Until the work's thread is done with the connection.
    going: Arc<AtomicBool>,
}

impl Target for Working {
    /// Asks until it has stopped: one that comes too soon is forgotten, and one that
    /// comes too late finds nothing, as no other work has started on the connection.
    fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async {
            while self.going.load(Ordering::SeqCst) {
                self.handle.interrupt();
                tokio::time::sleep(ASK_AGAIN).await;
            }
            Ok(())
        })
    }

    fn over(&self) {}
}

/// Lowered however the work ends, a panic included.
struct Going(Arc<AtomicBool>);

impl Drop for Going {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Held by whoever waits for the work: let go before it's done, the work is stopped.
struct Waiting(Arc<Working>);

impl Drop for Waiting {
    fn drop(&mut self) {
        if !self.0.going.load(Ordering::SeqCst) {
            return;
        }
        let working = self.0.clone();
        std::thread::spawn(move || {
            while working.going.load(Ordering::SeqCst) {
                working.handle.interrupt();
                std::thread::sleep(ASK_AGAIN);
            }
        });
    }
}

impl Working {
    /// Work about to start on `conn`, so whoever would stop it can be told first.
    pub(super) fn on(conn: &Conn) -> Arc<Self> {
        Arc::new(Self { handle: conn.raw().interrupt_handle(), going: Arc::new(AtomicBool::new(true)) })
    }
}

/// Does `work` on `conn` on a thread for it, which `stop` can end, and gives the
/// connection back; `None` when the work took it down with it.
pub(super) async fn working<T: Send + 'static>(
    conn: Conn,
    stop: Option<&Stop>,
    work: impl FnOnce(&Conn) -> Result<T, Trouble> + Send + 'static,
) -> (Option<Conn>, Result<T, Trouble>) {
    let now = Working::on(&conn);
    if let Some(stop) = stop
        && !stop.watch(now.clone()).await
    {
        now.going.store(false, Ordering::SeqCst);
        return (Some(conn), Err(stop::stopped().into()));
    }
    let (conn, done) = doing(conn, now, work).await;
    let asked = stop.is_some_and(Stop::was_asked);
    if let Some(stop) = stop {
        stop.done().await;
    }
    (conn, if asked { done.map_err(|_| stop::stopped().into()) } else { done })
}

/// The same, for whoever sees to the stopping: `now` is this work, made for `conn`.
pub(super) async fn doing<T: Send + 'static>(
    conn: Conn,
    now: Arc<Working>,
    work: impl FnOnce(&Conn) -> Result<T, Trouble> + Send + 'static,
) -> (Option<Conn>, Result<T, Trouble>) {
    let going = now.going.clone();
    let waiting = Waiting(now);
    let ended = tokio::task::spawn_blocking(move || {
        let going = Going(going);
        let done = work(&conn);
        drop(going);
        (conn, done)
    })
    .await;
    drop(waiting);
    match ended {
        Ok((conn, done)) => (Some(conn), done),
        Err(_) => (None, Err(Failure::plain("DuckDB stopped unexpectedly.").into())),
    }
}

/// [`Conn::rows`] or [`Conn::whole`] for an export, in a read-only transaction, handed
/// across threads a row at a time.
pub(super) async fn stream(
    conn: Conn,
    sql: String,
    raw: bool,
    stop: &Stop,
    each: Each<'_>,
) -> Result<u64, Failure> {
    // A few rows wait at most, so a slow disk slows DuckDB rather than filling memory.
    let (send, mut receive) = tokio::sync::mpsc::channel::<Vec<Option<String>>>(256);
    let mut reading = std::pin::pin!(working(conn, Some(stop), move |conn| {
        let mut hand = |row| send.blocking_send(row).map_err(|_| stop::stopped());
        conn.reading(|conn| if raw { conn.whole(&sql, &mut hand) } else { conn.rows(&sql, &[], &mut hand) })
    }));
    let mut done = None;
    loop {
        tokio::select! {
            biased;
            row = receive.recv() => match row {
                Some(row) => each(row.into_iter().map(|v| v.map(Whole::from)).collect())?,
                None => break,
            },
            ended = &mut reading, if done.is_none() => done = Some(ended.1),
        }
    }
    let done = match done {
        Some(done) => done,
        None => reading.await.1,
    };
    done.map_err(Trouble::into_failure)
}
