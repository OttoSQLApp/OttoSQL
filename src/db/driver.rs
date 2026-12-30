//! How OttoSQL talks to one kind of database (reports/DuckDB and more
//! databases.md, step 1): one [`Driver`] for each client library, not for each
//! database. sqlx's is [`super::sqlx_driver::SqlxDriver`], for PostgreSQL, MySQL,
//! MariaDB and SQLite.
//!
//! A feature builds its SQL with the session's [`Dialect`] and asks its driver to
//! run it, so a database is added by writing a driver, a dialect and its answers to
//! [`super::can::Can`], not by going through every feature. Each action is a whole
//! piece of work (a page, an import, a commit), not a bare "run this": databases
//! differ in how they do them, and each driver does them its own way. None has a
//! default, so a new driver can't leave one out.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use futures_util::future::BoxFuture;

use super::browse::{Row, TableRef};
use super::bytes::Value;
use super::can::Can;
use super::catalog::{Catalog, ColumnsAndKey};
use super::check::{Check, Unanswered};
use super::dialect::{Dialect, Reading};
use super::import::{Load, Refused};
use super::query::{Outcome, QueryError};
use super::stop::Stop;
use super::stored::Whole;
use super::write::{CommitFailure, SchemaRun, Statement, Watch};
use super::{Failure, TestPool};

/// What [`Driver::value`] finds: the value's length in characters and the
/// value, or `None` when the row is gone. Where the column's type says whether it's
/// bytes, that isn't said here.
pub(crate) type Found = Option<(Option<i64>, Option<Value>)>;

/// How many values each row of a page has: the table's columns, then its key's, then one that
/// says what those are, where they don't. See [`super::dialect::Dialect::says_stored`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Width {
    pub columns: usize,
    pub key: usize,
    pub says: bool,
}

impl Width {
    pub fn all(self) -> usize {
        self.columns + self.key + usize::from(self.says)
    }
}

/// A row's values as an export hands them on, in order.
pub(crate) type Each<'a> = &'a mut (dyn FnMut(Vec<Option<Whole>>) -> Result<(), Failure> + Send);

pub(crate) trait Driver: Send + Sync {
    /// How its database writes SQL.
    fn dialect(&self) -> Dialect;

    /// What can be done here: its database's answers, but for a connection's own,
    /// such as one opened read-only.
    fn can(&self) -> Can;

    /// What its database says about itself.
    fn catalog(&self) -> &dyn Catalog;

    /// The server's name, as messages and the AI give it: MariaDB's is its own.
    fn server(&self) -> &'static str;

    /// The same database on connections of their own that won't change anything,
    /// which the database confirms as each connects: the read-only side (AI-11).
    fn read_only(&self) -> Arc<dyn Driver>;

    fn close(&self) -> BoxFuture<'_, ()>;

    /// Whether the server takes a connection made now, at the first try (CONN-15).
    fn reaches(&self) -> BoxFuture<'_, bool>;

    /// The rows `sql` gives from `offset`, `limit` of them, its two parameters,
    /// every one of its `width` columns text already, but for SQLite's: its key is as it is,
    /// and its text needn't be UTF-8. On a connection of its own,
    /// which `stop` can end; in a transaction `reading` begins, with its settings, when there is
    /// one.
    #[allow(clippy::too_many_arguments)]
    fn page<'a>(
        &'a self,
        sql: String,
        limit: i64,
        offset: i64,
        width: Width,
        stop: Option<&'a Stop>,
        reading: Option<Reading>,
    ) -> BoxFuture<'a, Result<Vec<Row>, Failure>>;

    /// The number a `SELECT count(*)` gives, likewise: `reading` begins its transaction.
    fn count<'a>(
        &'a self,
        sql: String,
        stop: &'a Stop,
        reading: Option<&'static str>,
    ) -> BoxFuture<'a, Result<i64, Failure>>;

    /// A connection to open a table on: what's asked of it goes one after another, in as few
    /// trips as it takes. `None` where nothing goes over a network, so there's none to save.
    fn opening(&self) -> Option<BoxFuture<'_, Result<Box<dyn Opening>, Failure>>>;

    /// One row's value by its key, bound in order: its length, and its first `limit`
    /// characters.
    fn value(&self, sql: String, key: Vec<String>, limit: usize) -> BoxFuture<'_, Result<Found, Failure>>;

    /// Hands each row `sql` gives to `each`, in a read-only transaction on a
    /// connection of its own, closed after; `raw` runs a query's own SQL, whose
    /// values come as their own types. `reading` starts the transaction. How many rows went.
    fn stream<'a>(
        &'a self,
        reading: Reading,
        sql: String,
        raw: bool,
        stop: &'a Stop,
        each: Each<'a>,
    ) -> BoxFuture<'a, Result<u64, Failure>>;

    /// A lookup of OttoSQL's own, in a read-only transaction: its rows as text.
    fn lookup(&self, sql: String) -> BoxFuture<'_, Result<Vec<Vec<String>>, Failure>>;

    /// Writes an import's rows, all or none, as [`super::import::write`] says.
    fn import<'a>(
        &'a self,
        load: &'a Load,
        stop: &'a AtomicBool,
        progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> BoxFuture<'a, Result<u64, Refused>>;

    /// One statement the AI's checks run, in a transaction rolled back after, on
    /// a connection of its own, within `within`; the first `keep` rows.
    fn check<'a>(
        &'a self,
        sql: &'a str,
        keep: usize,
        check: Check,
        within: Duration,
    ) -> BoxFuture<'a, Result<Outcome, Unanswered>>;

    /// The staged edits, then the schema changes, as [`super::write::commit`] says. One that takes
    /// long tells `watch` how far it is, and hears its Stop.
    fn commit<'a>(
        &'a self,
        edits: &'a [Statement],
        schema: &'a [SchemaRun],
        watch: &'a Watch,
    ) -> BoxFuture<'a, Result<(), CommitFailure>>;

    /// A connection of its own for a query tab, made as its others are, and never
    /// one of theirs: what it holds can't be handed on. Not for the read-only
    /// side, whose session refuses first ([`Session::writable`]).
    fn console(&self) -> BoxFuture<'_, Result<Box<dyn Connection>, Failure>>;

    /// For the tests alone: see [`TestPool`].
    fn test_pool(&self) -> Option<TestPool<'_>>;
}

/// A connection a table is opened on ([`Driver::opening`]).
pub(crate) trait Opening: Send {
    /// As [`Catalog::columns_and_key`], in one trip.
    fn columns_and_key<'a>(
        &'a mut self,
        table: &'a TableRef,
    ) -> BoxFuture<'a, Result<ColumnsAndKey, Failure>>;

    /// What `page` reads, if there's one to read, and what `count` counts, in one trip. The
    /// server gives up on the count after `within`, and on the page sooner. Both have to be OttoSQL's own SELECTs, with
    /// nothing in them that anyone wrote: they're run as they are, whatever they hold.
    fn page_and_count(
        self: Box<Self>,
        page: Option<FirstPage>,
        count: String,
        within: Duration,
    ) -> BoxFuture<'static, Result<Opened, Failure>>;
}

/// A table's first page, as it's asked for when it's opened.
pub(crate) struct FirstPage {
    pub sql: String,
    pub width: Width,
    /// What's set while it's read, and not for the count: [`Reading`]'s.
    pub settings: &'static [(&'static str, &'static str)],
}

/// What a table opens with.
pub(crate) struct Opened {
    /// `None` when it took longer than it was given, too.
    pub page: Option<Vec<Row>>,
    pub count: Counted,
}

pub(crate) enum Counted {
    Rows(i64),
    /// It took longer than it was given.
    TooLong,
    /// It wasn't counted, for another reason: it's to be asked on its own.
    Unknown,
}

/// A query tab's own connection ([`super::query::Console`], which keeps what's
/// open or set on it). Dropped, it's closed, and the server rolls back what was
/// open on it.
pub(crate) trait Connection: Send {
    /// Runs `sql` as it's written, keeping the first `keep` rows (all with
    /// `None`) and counting the rest.
    fn run<'a>(&'a mut self, sql: &'a str, keep: Option<usize>)
    -> BoxFuture<'a, Result<Outcome, QueryError>>;

    /// Whether it's still there. It may never say: whoever asks sets a limit.
    fn answers(&mut self) -> BoxFuture<'_, bool>;

    /// How long it's given for that.
    fn answers_within(&self) -> Duration {
        super::query::ANSWER_LIMIT
    }

    /// Puts `schema` first where names without one are looked for, before the
    /// server's own, or puts the server's own back; nothing to do on a database
    /// without such a path.
    fn follow_schema<'a>(&'a mut self, schema: Option<&'a str>) -> BoxFuture<'a, Result<(), Failure>>;

    /// Where names without a schema are looked for first now.
    fn leads_to(&mut self) -> BoxFuture<'_, Result<Leads, Failure>>;

    /// What to stop while it runs something.
    fn target(&self) -> Arc<dyn Target>;
}

/// Where a connection looks first for a name without a schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Leads {
    Schema(String),
    /// None that its path names is there.
    Nowhere,
    /// It has no path, or one that leads into another database than the window's.
    Elsewhere,
}

/// A connection running a query, to whoever would stop it ([`Stop`], which sees
/// to it that only that query is).
pub(crate) trait Target: Send + Sync {
    /// Ends the query running there. Fails, in the server's words, when it
    /// couldn't be told.
    fn stop(&self) -> BoxFuture<'_, Result<(), String>>;

    /// The query's over: whatever `stop` left there mustn't end the next one.
    fn over(&self);
}
