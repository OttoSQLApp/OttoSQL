//! The driver for ClickHouse (reports/ClickHouse.md), over HTTP. Each question is a request of
//! its own, with who's asking and every setting in it: there's no connection to sign in on, and
//! what a query tab sets is kept on the server under a name ([`console`]).
//!
//! [`way`] is how a server's reached, [`server`] what's asked of it and how the reading side is
//! kept to reading, [`answer`] and [`said`] what it says back, and [`stop`] how it's told to
//! stop. [`words`] reads the little of its SQL that has to be read here. [`catalog`] is what a
//! server says of its tables. [`edits`] writes the SQL that changes rows, and [`commit`] runs it and
//! finds out what came of it.
//!
//! ClickHouse has a Rust library of its own, `clickhouse`. In 0.15.3 it takes a row that ends in
//! an error's text, as every row of the server's own log of failed queries does, for a failure,
//! and can miss an error that comes in two pieces (its issues 504, 498 and 538; tried 29 Dec
//! 2026). A database client can't have either, so the asking is ours, on the HTTP library that's
//! in the app already.

mod answer;
mod catalog;
mod commit;
mod console;
mod ddl;
pub(super) mod edits;
pub(super) mod import;
mod line;
pub(super) mod made;
mod said;
mod server;
pub(super) mod stop;
mod way;
mod words;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::BoxFuture;
use rustls::RootCertStore;

use self::answer::Part;
pub(super) use self::catalog::unquoted;
use self::said::Trouble;
use self::server::{May, Server, With};
use self::stop::{Going, Running};
use super::browse::{Row, TableRef};
use super::can::Can;
use super::catalog::{Catalog, ColumnsAndKey};
use super::check::{Check, Unanswered};
use super::dialect::{Dialect, Reading};
use super::driver::{
    Connection, Counted, Driver, Each, FirstPage, Found, Opened, Opening, Target as _, Width,
};
use super::import::{Load, Refused};
use super::query::Outcome;
use super::stop::{Stop, stopped};
use super::stored::Whole;
use super::tunnel::Tunnel;
use super::write::{CommitFailure, SchemaRun, Statement, Watch};
use super::{Failure, TestPool};
use crate::model::{ConnectionConfig, HttpTls, is_clickhouse_cloud};

/// How long a table's first page is given as it opens: the columns wait for it, so one that's
/// slow is asked for once they show.
const PAGE_LIMIT: Duration = Duration::from_secs(1);

/// How long a ClickHouse Cloud service that's asleep is given to wake.
const AWAKE_WITHIN: Duration = Duration::from_secs(60);

/// Where a server is, and who's asking.
#[derive(Clone)]
pub(super) struct Address {
    pub host: String,
    pub port: u16,
    pub tls: Tls,
    /// The port on this computer that leads to it, over SSH. The certificate has to name `host`
    /// all the same.
    pub tunnel: Option<u16>,
    /// `default`, when it's empty.
    pub user: String,
    pub password: String,
    /// The user's own, when it's empty.
    pub database: String,
    /// How long getting through to it may take.
    pub limit: Duration,
}

/// Whether what's sent is encrypted. There's no asking which the server would like, as MySQL's
/// "Preferred" does: an address is `http` or `https`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tls {
    Off,
    On,
    /// Whoever's certificate it is.
    Unchecked,
}

impl Address {
    /// As messages name it.
    fn shown(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// How long the first answer is waited for. A ClickHouse Cloud service nobody used for a while
    /// is asleep: it can be connected to at once, and answers when it's awake, 18 seconds later
    /// (30 Dec 2026).
    fn patience(&self) -> Duration {
        match is_clickhouse_cloud(&self.host) {
            true => self.limit.max(AWAKE_WITHIN),
            false => self.limit,
        }
    }

    /// What's asked for in a request. Never what's connected to, which is [`way`]'s to know.
    fn origin(&self) -> String {
        let scheme = if self.tls == Tls::Off { "http" } else { "https" };
        let bare = self.host.contains(':') && !self.host.starts_with('[');
        let host = if bare { format!("[{}]", self.host) } else { self.host.clone() };
        format!("{scheme}://{host}:{}", self.port)
    }
}

/// A session's server.
pub(super) struct ClickhouseDriver {
    server: Server,
    can: Can,
    /// The way to it over SSH, which the reading side goes too. Gone once it's closed.
    tunnel: Arc<Mutex<Option<Tunnel>>>,
}

/// Signs in, and finds out what the login may do.
pub(super) async fn open(
    cfg: &ConnectionConfig,
    password: String,
    tunnel: Option<Tunnel>,
    limit: Duration,
) -> Result<ClickhouseDriver, Failure> {
    let to = &cfg.server;
    let tls = match to.http_tls {
        HttpTls::Off => Tls::Off,
        HttpTls::On => Tls::On,
        HttpTls::Unchecked => Tls::Unchecked,
    };
    let address = Address {
        host: to.host.trim().to_owned(),
        port: to.port,
        tls,
        tunnel: tunnel.as_ref().map(Tunnel::port),
        user: to.user.clone(),
        password,
        database: to.database.trim().to_owned(),
        limit,
    };
    let roots = if tls == Tls::On { way::trusted().await } else { RootCertStore::empty() };
    let server = Server::open(address, roots).await?;
    let can = Can::of(Dialect::Clickhouse);
    let can = match server.login().may {
        May::Change => can,
        May::Read | May::ReadWithSettings => can.login_reads(),
    };
    Ok(ClickhouseDriver { server, can, tunnel: Arc::new(Mutex::new(tunnel)) })
}

impl ClickhouseDriver {
    /// As the AI and the form are told it: `ClickHouse 26.12.10.4`.
    pub(super) fn version(&self) -> String {
        format!("ClickHouse {}", self.server.login().version)
    }

    /// The one its tables are looked for in.
    pub(super) fn database(&self) -> &str {
        &self.server.login().database
    }
}

/// A question of the app's own, which only ever reads.
fn reading<'a>(settings: &'a [(&'a str, &'a str)], params: &'a [&'a str]) -> With<'a> {
    With { settings, params, reads: true, ..With::default() }
}

/// Someone's own query, and what it sets, which goes beside it where the login takes that.
fn with_its_own(server: &Server, sql: &str) -> (String, Vec<words::Setting>) {
    let own = if server.login().settings { words::own_settings(sql) } else { None };
    own.unwrap_or_else(|| (sql.to_owned(), Vec::new()))
}

/// What's set where rows are read with their address, or found by it. A projection keeps a table's
/// rows again in another order, and 26.12 gives a row's place there when it answers from one: the
/// address of another row. Looked for by theirs, some rows weren't found, on 26.3 too
/// (29 Dec 2026).
const OF_THE_TABLE: (&str, &str) = ("optimize_use_projections", "0");

/// `settings`, and [`OF_THE_TABLE`].
fn addressed<'a>(settings: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    settings.iter().copied().chain([OF_THE_TABLE]).collect()
}

/// The number a count gives.
fn counted(outcome: &Outcome) -> Option<i64> {
    outcome.rows.first()?.first()?.as_deref()?.parse().ok()
}

impl Driver for ClickhouseDriver {
    fn dialect(&self) -> Dialect {
        Dialect::Clickhouse
    }

    fn can(&self) -> Can {
        self.can
    }

    fn catalog(&self) -> &dyn Catalog {
        self
    }

    fn server(&self) -> &'static str {
        "ClickHouse"
    }

    /// The same login: each question from here says it may only read, and the server is asked to
    /// say so back before the first ([`Server::start`]).
    fn read_only(&self) -> Arc<dyn Driver> {
        let (server, can) = (self.server.reader(), self.can.read_only());
        Arc::new(ClickhouseDriver { server, can, tunnel: self.tunnel.clone() })
    }

    /// There's nothing signed in to end. What's idle closes by itself.
    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            drop(self.tunnel.lock().unwrap_or_else(PoisonError::into_inner).take());
        })
    }

    fn reaches(&self) -> BoxFuture<'_, bool> {
        Box::pin(self.server.reaches())
    }

    /// It has no transactions: what keeps a page to reading is said in the question.
    fn page<'a>(
        &'a self,
        sql: String,
        limit: i64,
        offset: i64,
        width: Width,
        stop: Option<&'a Stop>,
        how: Option<Reading>,
    ) -> BoxFuture<'a, Result<Vec<Row>, Failure>> {
        Box::pin(async move {
            let (limit, offset) = (limit.to_string(), offset.to_string());
            let params = [limit.as_str(), offset.as_str()];
            let settings = addressed(how.map_or(&[], |how| how.settings));
            let with = reading(&settings, &params);
            let page = self.server.ask_with(&sql, with, None, stop).await.map_err(Trouble::into_failure)?;
            debug_assert!(page.rows.iter().all(|row| row.len() == width.all()));
            Ok(page.rows)
        })
    }

    fn count<'a>(
        &'a self,
        sql: String,
        stop: &'a Stop,
        _reading: Option<&'static str>,
    ) -> BoxFuture<'a, Result<i64, Failure>> {
        Box::pin(async move {
            let asked = self.server.ask_with(&sql, reading(&[], &[]), Some(1), Some(stop)).await;
            let answer = asked.map_err(Trouble::into_failure)?;
            counted(&answer).ok_or_else(|| Failure::plain("The count didn't return a number."))
        })
    }

    fn opening(&self) -> Option<BoxFuture<'_, Result<Box<dyn Opening>, Failure>>> {
        let server = self.server.clone();
        Some(Box::pin(async { Ok(Box::new(Opens(server)) as Box<dyn Opening>) }))
    }

    fn value(&self, sql: String, key: Vec<String>, _limit: usize) -> BoxFuture<'_, Result<Found, Failure>> {
        Box::pin(async move {
            let key: Vec<&str> = key.iter().map(String::as_str).collect();
            let asked = self.server.ask_with(&sql, reading(&[OF_THE_TABLE], &key), Some(1), None).await;
            let row = asked.map_err(Trouble::into_failure)?.rows.into_iter().next();
            Ok(row.map(|row| {
                let mut row = row.into_iter();
                let length = row.next().flatten().and_then(|n| n.parse().ok());
                (length, row.next().flatten().map(|value| String::from(value).into()))
            }))
        })
    }

    /// Each value as it's printed, whichever SQL it's of. Rows about the others, as `WITH TOTALS`
    /// gives, aren't among them.
    fn stream<'a>(
        &'a self,
        how: Reading,
        sql: String,
        a_query: bool,
        stop: &'a Stop,
        each: Each<'a>,
    ) -> BoxFuture<'a, Result<u64, Failure>> {
        Box::pin(async move {
            let running = Running::on(&self.server);
            if !stop.watch(running.clone()).await {
                return Err(stopped());
            }
            let going = Going::on(running);
            let (sql, own) = if a_query { with_its_own(&self.server, &sql) } else { (sql, Vec::new()) };
            let with = With { own: &own, ..reading(how.settings, &[]) };
            let done = stream(&self.server, &sql, with, &going.0.id, each).await;
            // One that isn't at its end is stopped on the server, too: nobody's there for it.
            if done.is_ok() {
                going.0.over();
            }
            stop.done().await;
            match done {
                Err(_) if stop.was_asked() => Err(stopped()),
                done => done,
            }
        })
    }

    fn lookup(&self, sql: String) -> BoxFuture<'_, Result<Vec<Vec<String>>, Failure>> {
        Box::pin(async move {
            // A file's values are asked about in these, read as they will be by the INSERT, and one
            // of them can be long.
            let settings = [import::READ[0], import::READ[1], ("max_query_size", "1000000000")];
            let asked = self.server.ask_with(&sql, reading(&settings, &[]), None, None).await;
            let rows = asked.map_err(Trouble::into_failure)?.rows;
            let text = |value: Option<Box<str>>| value.map(String::from).unwrap_or_default();
            Ok(rows.into_iter().map(|row| row.into_iter().map(text).collect()).collect())
        })
    }

    fn import<'a>(
        &'a self,
        load: &'a Load,
        stop: &'a AtomicBool,
        progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> BoxFuture<'a, Result<u64, Refused>> {
        Box::pin(import::import(&self.server, load, stop, progress))
    }

    /// Nothing it's asked here would change anything, so there's nothing to roll back. Past its
    /// time it's let go of, and what nobody's waiting for is stopped ([`Going`]).
    fn check<'a>(
        &'a self,
        sql: &'a str,
        keep: usize,
        check: Check,
        within: Duration,
    ) -> BoxFuture<'a, Result<Outcome, Unanswered>> {
        Box::pin(async move {
            // Only a plan's is someone's own query: a count's is the AI's, and it's told not to.
            let (sql, own) = match check {
                Check::Explain => with_its_own(&self.server, sql),
                Check::Count => (sql.to_owned(), Vec::new()),
            };
            let with = With { own: &own, ..reading(&[], &[]) };
            let asked = self.server.ask_with(&sql, with, Some(keep), None);
            match tokio::time::timeout(within, asked).await {
                Ok(done) => Ok(done.map_err(Trouble::into_failure)?),
                Err(_) => Err(Unanswered::TookTooLong(within)),
            }
        })
    }

    /// The rows' own changes first, as everywhere: they're of the table as it's shown.
    fn commit<'a>(
        &'a self,
        edits: &'a [Statement],
        schema: &'a [SchemaRun],
        watch: &'a Watch,
    ) -> BoxFuture<'a, Result<(), CommitFailure>> {
        Box::pin(async move {
            let tables = ddl::Tables::new(&self.server, edits, schema, watch).await?;
            commit::commit(self, edits, tables.count(), watch).await?;
            tables.commit().await
        })
    }

    fn console(&self) -> BoxFuture<'_, Result<Box<dyn Connection>, Failure>> {
        let console = console::ClickConsole::on(self.server.clone());
        Box::pin(async { Ok(Box::new(console) as Box<dyn Connection>) })
    }

    fn test_pool(&self) -> Option<TestPool<'_>> {
        None
    }
}

async fn stream(
    server: &Server,
    sql: &str,
    with: With<'_>,
    id: &str,
    each: Each<'_>,
) -> Result<u64, Failure> {
    let mut answer = server.start(sql, with, id).await.map_err(Trouble::into_failure)?;
    let (mut rows, mut about) = (0, false);
    // To its end all the same: it can still say that it failed.
    while let Some(part) = answer.next().await.map_err(Trouble::into_failure)? {
        match part {
            Part::Row(row) if !about => {
                each(row.into_iter().map(|v| v.map(|v| Whole::from(String::from(v)))).collect())?;
                rows += 1;
            }
            Part::Row(_) => {}
            Part::About => about = true,
        }
    }
    Ok(rows)
}

/// Opening a table: its columns, then its first page and its count, both at once.
struct Opens(Server);

impl Opening for Opens {
    fn columns_and_key<'a>(
        &'a mut self,
        table: &'a TableRef,
    ) -> BoxFuture<'a, Result<ColumnsAndKey, Failure>> {
        Box::pin(catalog::columns_and_key(&self.0, table))
    }

    fn page_and_count(
        self: Box<Self>,
        page: Option<FirstPage>,
        count: String,
        within: Duration,
    ) -> BoxFuture<'static, Result<Opened, Failure>> {
        Box::pin(async move {
            // One that takes too long is let go of, which stops it.
            let first = async {
                let Some(page) = page else { return Ok(None) };
                let settings = addressed(page.settings);
                let asked = self.0.ask_with(&page.sql, reading(&settings, &[]), None, None);
                match tokio::time::timeout(PAGE_LIMIT.min(within), asked).await {
                    Ok(done) => done.map(|page| Some(page.rows)),
                    Err(_) => Ok(None),
                }
            };
            let all = tokio::time::timeout(within, self.0.ask_with(&count, reading(&[], &[]), Some(1), None));
            let (page, count) = tokio::join!(first, all);
            let count = match count {
                Ok(Ok(count)) => counted(&count).map_or(Counted::Unknown, Counted::Rows),
                Ok(Err(trouble)) => match trouble.into_failure() {
                    failure if failure.broken => return Err(failure),
                    _ => Counted::Unknown,
                },
                Err(_) => Counted::TooLong,
            };
            Ok(Opened { page: page.map_err(Trouble::into_failure)?, count })
        })
    }
}

#[cfg(test)]
mod tests;
