//! A query tab's own connection to a DuckDB engine: what's open or set on it stays there.

use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;

use super::engine::Conn;
use super::read::{self, Said, Trouble, Working, doing};
use crate::db::Failure;
use crate::db::dialect::Dialect;
use crate::db::driver::{Connection, Leads, Target};
use crate::db::query::{Outcome, QueryError};

pub(super) struct DuckConsole {
    /// `None` once a run took it down, or was let go of before it ended.
    conn: Option<Conn>,
    /// The next run, when whoever would stop it has been given it already.
    next: Mutex<Option<Arc<Working>>>,
}

/// Where a connection that's gone would be stopped: nowhere.
struct Gone;

impl Target for Gone {
    fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn over(&self) {}
}

impl DuckConsole {
    pub(super) fn on(conn: Conn) -> Self {
        Self { conn: Some(conn), next: Mutex::new(None) }
    }

    async fn on_it<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(&Conn) -> Result<T, Trouble> + Send + 'static,
    ) -> Result<T, Trouble> {
        let next = self.next.lock().unwrap_or_else(PoisonError::into_inner).take();
        let conn =
            self.conn.take().ok_or_else(|| Failure::plain("DuckDB closed this query's connection."))?;
        let now = next.unwrap_or_else(|| Working::on(&conn));
        let (conn, done) = doing(conn, now, work).await;
        self.conn = conn;
        done
    }
}

impl Connection for DuckConsole {
    fn run<'a>(
        &'a mut self,
        sql: &'a str,
        keep: Option<usize>,
    ) -> BoxFuture<'a, Result<Outcome, QueryError>> {
        Box::pin(async move {
            let own = sql.to_owned();
            let commits = read::commits(sql);
            let done = self
                .on_it(move |conn| {
                    if !commits {
                        return conn.run(&own, keep);
                    }
                    conn.still_going()?;
                    // One that fails ends its transaction all the same.
                    conn.run(&own, keep).inspect_err(|_| {
                        let _ = conn.raw().execute_batch("ROLLBACK");
                    })
                })
                .await;
            done.map_err(|trouble| QueryError { over: commits, ..query_error(trouble) })
        })
    }

    fn answers(&mut self) -> BoxFuture<'_, bool> {
        let there = self.conn.is_some();
        Box::pin(async move { there })
    }

    /// What DuckDB looks in itself (`main`, and its own functions) stays behind it. One that
    /// isn't there is found before it's set: that would fail, and end a transaction.
    fn follow_schema<'a>(&'a mut self, schema: Option<&'a str>) -> BoxFuture<'a, Result<(), Failure>> {
        let set = match schema.filter(|s| Some(*s) != Dialect::Duckdb.home_schema()) {
            Some(schema) => {
                let path = format!("{},main", Dialect::Duckdb.quote(schema));
                format!("SET search_path = {}", Dialect::Duckdb.text_literal(&path))
            }
            // Where it looks unless told otherwise.
            None => "RESET search_path".to_owned(),
        };
        let wanted = schema.map(str::to_owned);
        Box::pin(async move {
            let done = self
                .on_it(move |conn| {
                    if let Some(gone) = &wanted
                        && !conn.has_schema(gone)?
                    {
                        let what = format!("The schema {gone} isn't there any more");
                        return Err(Failure::new(what, "Pick another in the toolbar.").into());
                    }
                    Ok(conn.raw().execute_batch(&set)?)
                })
                .await;
            done.map_err(|trouble| match trouble {
                Trouble::Ours(failure) => failure,
                said => {
                    let what = said.into_failure().message;
                    Failure::new(what, "Couldn't switch the query connection's schema.")
                }
            })
        })
    }

    fn leads_to(&mut self) -> BoxFuture<'_, Result<Leads, Failure>> {
        Box::pin(async move {
            let done = self
                .on_it(|conn| {
                    let ask = "SELECT current_database(), current_schema()";
                    let (database, schema): (String, String) =
                        conn.raw().query_row(ask, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
                    // Another file, that a query tab attached and went into.
                    let here = database == conn.engine().catalog();
                    Ok(if here { Leads::Schema(schema) } else { Leads::Elsewhere })
                })
                .await;
            done.map_err(Trouble::into_failure)
        })
    }

    fn target(&self) -> Arc<dyn Target> {
        let Some(conn) = &self.conn else { return Arc::new(Gone) };
        let now = Working::on(conn);
        *self.next.lock().unwrap_or_else(PoisonError::into_inner) = Some(now.clone());
        now
    }
}

fn query_error(trouble: Trouble) -> QueryError {
    let (position, fixable) = match &trouble {
        Trouble::DuckDb(said) => (said.position, said.fixable()),
        Trouble::Ours(_) => (None, false),
    };
    let unknown = |what: &[&str]| matches!(&trouble, Trouble::DuckDb(Said { message, .. }) if what.iter().any(|w| message.contains(w)));
    let hint = if unknown(&["Table with name"]) && unknown(&["does not exist"]) {
        Some("Check the table name and the schema it's in.".to_owned())
    } else if unknown(&["Referenced column"]) {
        Some("Check the column name.".to_owned())
    } else {
        None
    };
    let failure = trouble.into_failure();
    QueryError {
        failure: Failure { hint: failure.hint.or(hint), ..failure },
        position,
        fixable,
        lost: None,
        over: false,
    }
}
