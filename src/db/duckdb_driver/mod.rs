//! The driver for DuckDB files (reports/DuckDB and more databases.md): a file has one
//! engine ([`engine`]), which everything here asks for a connection of its own, and each
//! piece of work runs on a thread for it ([`read`]).
//!
//! On an engine opened for changes, rows and tables can be changed ([`write`]) and rows brought
//! in from a file ([`import`]), and a query tab runs anything.

mod catalog;
mod console;
mod count;
mod engine;
mod import;
mod read;
mod write;

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use duckdb::types::Value;
use futures_util::future::BoxFuture;

use self::engine::{Conn, Held};
use self::read::{Trouble, working};
use super::browse::Row;
use super::can::Can;
use super::catalog::Catalog;
use super::check::{Check, Unanswered};
use super::dialect::{Dialect, Reading};
use super::driver::{Connection, Driver, Each, Found, Opening, Width};
use super::import::{Load, Refused};
use super::query::Outcome;
use super::stop::Stop;
use super::write::{CommitFailure, SchemaRun, Statement, Watch};
use super::{Failure, TestPool};

/// Whether a DuckDB engine has this file open: then nothing else here may open it, not
/// even to look, or another program could change it under us.
pub(super) fn has(path: &Path) -> bool {
    engine::has(path)
}

pub(super) use catalog::takes_from;
pub(super) use engine::{is_one, is_sqlite, name, sqlite_has, sqlite_opens};

/// A session's file, on its engine.
pub(super) struct DuckDriver {
    /// Until it's closed. What's running then keeps the engine until it's done.
    held: Mutex<Option<Held>>,
    can: Can,
    /// The read-only side's: everything runs in a transaction that can't change
    /// anything, whatever the engine is open for.
    reads: bool,
}

/// Opens a file for a session; `change`: so it can be changed. It may be a large one, or
/// have changes to take in after a crash, so on a thread for it.
pub(super) async fn open(path: &Path, change: bool) -> Result<DuckDriver, Failure> {
    let path = path.to_owned();
    let held = tokio::task::spawn_blocking(move || engine::open(&path, change))
        .await
        .map_err(|_| Failure::plain("DuckDB stopped unexpectedly."))??;
    let can = Can::of(Dialect::Duckdb);
    let can = if held.can_change() { can } else { can.read_only() };
    Ok(DuckDriver { held: Mutex::new(Some(held)), can, reads: false })
}

impl DuckDriver {
    fn connect(&self) -> Result<Conn, Failure> {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let held = held.as_ref().ok_or_else(|| Failure::plain("The file has been closed."))?;
        held.connect().map_err(|e| Trouble::from(e).into_failure())
    }

    /// Does `work` on a connection of its own, in a read-only transaction when it's to
    /// be (`reading`) or this is the read-only side.
    async fn work<T: Send + 'static>(
        &self,
        stop: Option<&Stop>,
        reading: bool,
        work: impl FnOnce(&Conn) -> Result<T, Trouble> + Send + 'static,
    ) -> Result<T, Trouble> {
        let conn = self.connect()?;
        let reading = reading || self.reads;
        working(conn, stop, move |conn| if reading { conn.reading(work) } else { work(conn) }).await.1
    }

    /// What a transaction that changes something begins with, which on the read-only side is
    /// one that can't.
    fn begin(&self) -> &'static str {
        if self.reads { Dialect::Duckdb.begin_read_only() } else { "BEGIN TRANSACTION" }
    }

    /// The rows a question of the catalog's gives, with its one parameter or two.
    async fn ask(&self, sql: String, params: Vec<String>) -> Result<Vec<Vec<Option<String>>>, Failure> {
        let params: Vec<Value> = params.into_iter().map(Value::Text).collect();
        self.work(None, false, move |conn| conn.all(&sql, &params)).await.map_err(Trouble::into_failure)
    }
}

impl Driver for DuckDriver {
    fn dialect(&self) -> Dialect {
        Dialect::Duckdb
    }

    fn can(&self) -> Can {
        self.can
    }

    fn catalog(&self) -> &dyn Catalog {
        self
    }

    fn server(&self) -> &'static str {
        "DuckDB"
    }

    /// The same engine, as a file has only one: what makes this side read-only is the
    /// transaction everything here runs in, which DuckDB sees to.
    fn read_only(&self) -> Arc<dyn Driver> {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner).clone();
        Arc::new(DuckDriver { held: Mutex::new(held), can: self.can.read_only(), reads: true })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            let held = self.held.lock().unwrap_or_else(PoisonError::into_inner).take();
            // The last to let go closes the file, which may have changes to write down.
            let _ = tokio::task::spawn_blocking(move || drop(held)).await;
        })
    }

    /// There's no server to lose. A file gone from its folder is still open here.
    fn reaches(&self) -> BoxFuture<'_, bool> {
        Box::pin(async { self.connect().is_ok() })
    }

    fn page<'a>(
        &'a self,
        sql: String,
        limit: i64,
        offset: i64,
        width: Width,
        stop: Option<&'a Stop>,
        reading: Option<Reading>,
    ) -> BoxFuture<'a, Result<Vec<Row>, Failure>> {
        Box::pin(async move {
            let params = [Value::BigInt(limit), Value::BigInt(offset)];
            let rows = self.work(stop, reading.is_some(), move |conn| conn.all(&sql, &params)).await;
            let rows = rows.map_err(Trouble::into_failure)?;
            Ok(rows
                .into_iter()
                .map(|row| row.into_iter().take(width.all()).map(|v| v.map(String::into_boxed_str)).collect())
                .collect())
        })
    }

    fn count<'a>(
        &'a self,
        sql: String,
        stop: &'a Stop,
        reading: Option<&'static str>,
    ) -> BoxFuture<'a, Result<i64, Failure>> {
        Box::pin(async move {
            let rows = self.work(Some(stop), reading.is_some(), move |conn| conn.all(&sql, &[])).await;
            let rows = rows.map_err(Trouble::into_failure)?;
            let n = rows.first().and_then(|row| row.first()?.as_deref()?.parse().ok());
            n.ok_or_else(|| Failure::plain("The count didn't return a number."))
        })
    }

    fn opening(&self) -> Option<BoxFuture<'_, Result<Box<dyn Opening>, Failure>>> {
        // A file on this computer.
        None
    }

    fn value(&self, sql: String, key: Vec<String>, _limit: usize) -> BoxFuture<'_, Result<Found, Failure>> {
        Box::pin(async move {
            let row = self.ask(sql, key).await?.into_iter().next();
            Ok(row.map(|row| {
                let mut row = row.into_iter();
                let length = row.next().flatten().and_then(|n| n.parse().ok());
                (length, row.next().flatten().map(Into::into))
            }))
        })
    }

    /// It has one way to start a transaction that can only read.
    fn stream<'a>(
        &'a self,
        _reading: Reading,
        sql: String,
        raw: bool,
        stop: &'a Stop,
        each: Each<'a>,
    ) -> BoxFuture<'a, Result<u64, Failure>> {
        Box::pin(async move { read::stream(self.connect()?, sql, raw, stop, each).await })
    }

    fn lookup(&self, sql: String) -> BoxFuture<'_, Result<Vec<Vec<String>>, Failure>> {
        Box::pin(async move {
            let rows = self.work(None, true, move |conn| conn.all(&sql, &[])).await;
            let rows = rows.map_err(Trouble::into_failure)?;
            Ok(rows.into_iter().map(|row| row.into_iter().map(Option::unwrap_or_default).collect()).collect())
        })
    }

    /// On the read-only side it's DuckDB that refuses, as it does a commit there.
    fn import<'a>(
        &'a self,
        load: &'a Load,
        stop: &'a AtomicBool,
        progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> BoxFuture<'a, Result<u64, Refused>> {
        Box::pin(async move {
            let conn = self.connect().map_err(|f| Refused::plain(f.message))?;
            import::import(conn, self.begin(), load, stop, progress).await
        })
    }

    /// DuckDB has no time limit of its own: past it, the work is let go of, and
    /// [`read::doing`] stops what nobody's waiting for.
    fn check<'a>(
        &'a self,
        sql: &'a str,
        keep: usize,
        check: Check,
        within: Duration,
    ) -> BoxFuture<'a, Result<Outcome, Unanswered>> {
        Box::pin(async move {
            let sql = sql.to_owned();
            let conn = self.connect()?;
            // DuckDB refuses even the plan of a change in a read-only transaction. EXPLAIN
            // never runs what it plans, so it goes in an ordinary one, rolled back.
            let ordinary = match check {
                Check::Explain => !self.reads,
                Check::Count => false,
            };
            let asked = working(conn, None, move |conn| {
                if ordinary {
                    conn.raw().execute_batch("BEGIN")?;
                    let planned = conn.run(&sql, Some(keep));
                    let _ = conn.raw().execute_batch("ROLLBACK");
                    planned
                } else {
                    conn.reading(|conn| conn.run(&sql, Some(keep)))
                }
            });
            match tokio::time::timeout(within, asked).await {
                Ok((_, done)) => Ok(done.map_err(Trouble::into_failure)?),
                Err(_) => Err(Unanswered::TookTooLong(within)),
            }
        })
    }

    /// On the read-only side it's DuckDB that refuses, as the transaction can't change
    /// anything.
    fn commit<'a>(
        &'a self,
        edits: &'a [Statement],
        schema: &'a [SchemaRun],
        _watch: &'a Watch,
    ) -> BoxFuture<'a, Result<(), CommitFailure>> {
        Box::pin(async move {
            let (begin, edits) = (self.begin(), edits.to_vec());
            let schema: Vec<String> = schema.iter().flat_map(|run| run.statements.clone()).collect();
            let work = move |conn: &Conn| Ok(conn.commit(begin, &edits, &schema)?);
            let committed = working(self.connect()?, None, work);
            Ok(committed.await.1.map_err(Trouble::into_failure)?)
        })
    }

    fn console(&self) -> BoxFuture<'_, Result<Box<dyn Connection>, Failure>> {
        Box::pin(async {
            let console = console::DuckConsole::on(self.connect()?);
            Ok(Box::new(console) as Box<dyn Connection>)
        })
    }

    fn test_pool(&self) -> Option<TestPool<'_>> {
        None
    }
}

#[cfg(test)]
mod tests;
