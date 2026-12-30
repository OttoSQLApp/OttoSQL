//! Running SQL a person typed. Each data window runs its queries on one
//! dedicated connection, its console, so a BEGIN in one run and a COMMIT in
//! the next land on the same connection, as do SET and temporary tables. It's
//! a connection of its own, opened with the pool's settings, never one of the
//! pool's: what it holds can't be handed on, and one gone stale with the rest
//! (a laptop asleep, a VPN switched) is replaced without waiting on theirs.
//!
//! The SQL goes to the server exactly as written. Results come back as text
//! the server formats (PostgreSQL and MySQL send query results as text; SQLite
//! converts on read), so any type displays the way the database prints it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::browse::Row;
use super::check;
use super::dialect::Dialect;
use super::driver::{Connection, Leads};
use super::held::{Held, Lost, steers_transaction};
use super::stop::{self, Stop};
use super::stored::{Stored, Whole};
use super::{Failure, Session};
use crate::editor::sql::wrapped;

/// A connection set aside for one window's queries.
pub struct Console {
    connection: Box<dyn Connection>,
    dialect: Dialect,
    /// The schema first on its search path, which the toolbar's is to be (WS-18).
    first: Path,
    /// Whether it was put there in the transaction that's open, which may undo it as it ends.
    first_since_begin: bool,
    /// Whether what ran may have moved the path since the server was last asked where it leads.
    path_due: bool,
    /// Whether the SQL itself moved it in the transaction that's open, after the toolbar did.
    moved_since_begin: bool,
    /// What's open or set on it, which would go with it if it dropped.
    held: Held,
    /// Whether what ran on it may have changed the window's lists since they were last read.
    lists_stale: bool,
    /// When it last ran something.
    used: Instant,
}

/// What a connection's search path starts with.
#[derive(Clone, Debug, PartialEq)]
enum Path {
    /// As the server has it for this login, and which schema that is, once asked. It counts as
    /// the home one's, which is what a window starts on.
    Own(Option<String>),
    /// This schema: `placed` here, for the toolbar's, or found there.
    Leads { schema: String, placed: bool },
    /// Whichever it was before a transaction that's been undone, or none that's there.
    Unsure,
}

/// How long a console may sit unused before it's asked whether it's still
/// there before a run (design/reconnect.html): after sleep or a VPN change it
/// may be gone with nothing said. One that holds something is always asked.
static IDLE_CHECK_MS: AtomicU64 = AtomicU64::new(30_000);

/// How long it's given to answer: a network gone quiet doesn't hang the run.
pub(super) const ANSWER_LIMIT: Duration = Duration::from_secs(3);

/// For tests: how long a console may sit unused before it's asked.
#[doc(hidden)]
pub fn check_idle_after(after: Duration) {
    IDLE_CHECK_MS.store(after.as_millis() as u64, Ordering::Relaxed);
}

impl Session {
    /// Opens a connection to keep for queries: the pool's settings, its own
    /// connection.
    pub async fn console(&self) -> Result<Console, Failure> {
        self.writable()?;
        Ok(Console {
            connection: self.driver().console().await?,
            dialect: self.dialect(),
            first: Path::Own(None),
            first_since_begin: false,
            path_due: false,
            moved_since_begin: false,
            held: Held::default(),
            lists_stale: false,
            used: Instant::now(),
        })
    }
}

impl Console {
    /// Lets the connection go: closing it, the server rolls back a transaction
    /// left open on it. Never handed to anyone else, where MySQL's next START
    /// TRANSACTION would have committed it (found 2026-12-18).
    pub fn discard(self) {
        drop(self);
    }

    /// What's open or set on it, as far as what ran on it tells.
    pub fn held(&self) -> &Held {
        &self.held
    }

    /// Takes in a statement that ran without failing, as written, from `line`.
    pub fn ran(&mut self, statement: &str, line: usize) {
        // One that EXPLAIN ANALYZE ran changed what it changes.
        let statement = wrapped(statement, self.dialect).unwrap_or(statement);
        self.held.ran(statement, line, self.dialect);
        self.path_due |= check::may_move_path(statement, self.dialect);
        if steers_transaction(statement, self.dialect) {
            if std::mem::take(&mut self.first_since_begin) {
                // The server may have undone the switch with the rest, so it's made again. A
                // COMMIT too: of a transaction that has failed, it's a rollback.
                self.first = Path::Unsure;
                self.path_due = false;
            } else {
                // One the SQL made isn't: the server is asked where that leaves it.
                self.path_due |= self.moved_since_begin;
            }
            self.moved_since_begin &= self.held.transaction.is_some();
        }
    }

    /// Before `statement` runs: its names without a schema are to mean the window's picked
    /// one ([`Self::follow_schema`]). One that ends a transaction names nothing and runs as
    /// it is, as a transaction that has failed takes nothing else.
    pub async fn before(&mut self, statement: &str, schema: Option<&str>) -> Result<(), Failure> {
        // Whatever comes of it: a CALL that fails may have made a table first.
        self.lists_stale |= check::may_change_lists(statement, self.dialect);
        if steers_transaction(statement, self.dialect) {
            return Ok(());
        }
        self.follow_schema(schema).await?;
        // Where the server's own path leads, to know whether this moves it.
        if self.first == Path::Own(None)
            && check::may_move_path(statement, self.dialect)
            && let Ok(Leads::Schema(schema)) = self.connection.leads_to().await
        {
            self.first = Path::Own(Some(schema));
        }
        Ok(())
    }

    /// Where a run left names without a schema to be looked for, when it moved that: the
    /// schema, or none, and then the next run is taken back to the window's.
    pub async fn moved_to(&mut self) -> Option<Option<String>> {
        if !std::mem::take(&mut self.path_due) {
            return None;
        }
        match tokio::time::timeout(ANSWER_LIMIT, self.connection.leads_to()).await {
            Ok(Ok(Leads::Schema(now))) => {
                match &self.first {
                    Path::Own(Some(own)) if *own == now => return None,
                    // Kept as the SQL wrote it, when that's what set it.
                    Path::Leads { schema, .. } if *schema == now => {
                        self.first = Path::Leads { schema: now, placed: false };
                        return None;
                    }
                    Path::Own(_) | Path::Leads { .. } | Path::Unsure => {}
                }
                self.first = Path::Leads { schema: now.clone(), placed: false };
                self.first_since_begin = false;
                self.moved_since_begin = self.held.transaction.is_some();
                Some(Some(now))
            }
            Ok(Ok(Leads::Nowhere)) => {
                self.first = Path::Unsure;
                Some(None)
            }
            Ok(Ok(Leads::Elsewhere)) => None,
            // In a transaction that has failed, say: asked again after the next run.
            Ok(Err(_)) | Err(_) => {
                self.path_due = true;
                None
            }
        }
    }

    /// Whether the window's lists of tables, views and functions are to be read again, said
    /// once. Not while a transaction is open: nobody else sees what it made until it ends.
    pub fn lists_due(&mut self) -> bool {
        self.held.transaction.is_none() && std::mem::take(&mut self.lists_stale)
    }

    /// Whether it's still there, asked only when it holds something or has
    /// sat unused a while, and given a few seconds to say so.
    pub async fn answers(&mut self) -> bool {
        let idle = Duration::from_millis(IDLE_CHECK_MS.load(Ordering::Relaxed));
        if self.held.is_empty() && self.used.elapsed() < idle {
            return true;
        }
        let limit = self.connection.answers_within();
        matches!(tokio::time::timeout(limit, self.connection.answers()).await, Ok(true))
    }

    /// Puts `schema` first on the search path, before the server's own, so a
    /// name without a schema means the window's picked one (WS-18); `None`
    /// puts the server's own back. Only PostgreSQL and DuckDB have a path to follow.
    async fn follow_schema(&mut self, schema: Option<&str>) -> Result<(), Failure> {
        let there = match (&self.first, schema) {
            (Path::Leads { schema: first, .. }, Some(schema)) => first == schema,
            // One the SQL itself set stays, where the toolbar has none to say.
            (Path::Leads { placed, .. }, None) => !placed,
            (Path::Own(_), Some(schema)) => self.dialect.home_schema() == Some(schema),
            (Path::Own(_), None) => true,
            (Path::Unsure, _) => false,
        };
        if there {
            return Ok(());
        }
        self.connection.follow_schema(schema).await?;
        self.first = match schema {
            Some(schema) => Path::Leads { schema: schema.to_owned(), placed: true },
            None => Path::Own(None),
        };
        self.first_since_begin = self.held.transaction.is_some();
        self.moved_since_begin = false;
        Ok(())
    }
}

/// How many of a statement's results are kept: a procedure that selects in a loop can have
/// thousands.
pub const MOST_RESULTS: usize = 100;

/// What a statement produced: its rows, or how many it changed. A procedure can select more
/// than once, and each time is a result of its own, with columns of its own.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// Column names, when the statement returned rows.
    pub columns: Vec<String>,
    /// Each column's type, as the server names it.
    pub types: Vec<String>,
    /// The rows kept, up to the cap asked for; values as display text.
    pub rows: Vec<Row>,
    /// What each kept row's values are, where a column's type doesn't say: on SQLite.
    pub stored: Vec<Box<[Option<Stored>]>>,
    /// How many rows came back in all.
    pub total: u64,
    /// Rows inserted, updated or deleted.
    pub affected: u64,
    pub elapsed: Duration,
    /// A procedure selected and no rows came: sqlx doesn't say such a result's columns.
    pub no_rows: bool,
    /// The results after this one, up to [`MOST_RESULTS`] with it.
    pub more: Vec<Outcome>,
    /// How many there were past those.
    pub left_out: u64,
}

impl Outcome {
    /// What a kept value is, where its column's type doesn't say; `None` for NULL.
    pub fn stored(&self, row: usize, col: usize) -> Option<Stored> {
        *self.stored.get(row)?.get(col)?
    }

    /// A kept row's values as they're shown, with what each is.
    pub fn values(&self, row: usize) -> Vec<Option<Whole>> {
        let shown = self.rows.get(row).map(|r| &r[..]).unwrap_or_default();
        let value = |(col, v): (usize, &Option<Box<str>>)| {
            let text = v.as_deref()?.to_owned();
            Some(Whole { text, stored: self.stored(row, col) })
        };
        shown.iter().enumerate().map(value).collect()
    }
}

/// A failed run, and where in the SQL the server says it went wrong.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryError {
    pub failure: Failure,
    /// A byte offset into the SQL that ran.
    pub position: Option<usize>,
    /// Whether changing the SQL could fix it: a syntax error, a name that
    /// doesn't exist, a wrong type. Not a lost connection, a missing
    /// permission or a broken constraint. The AI's Fix is offered for these.
    pub fixable: bool,
    /// Not run, because the connection had dropped and took this with it
    /// (design/reconnect.html).
    pub lost: Option<Lost>,
    /// Whether the transaction that was open has ended with it, as after a ROLLBACK.
    pub over: bool,
}

impl QueryError {
    /// A failure that's neither the SQL's nor the connection's.
    pub fn plain(failure: Failure) -> Self {
        Self { failure, position: None, fixable: false, lost: None, over: false }
    }

    /// The run that found its connection gone, with what went with it; `None`
    /// when it held nothing, and the run can go on, on a new one.
    pub fn not_run(held: &Held) -> Option<Self> {
        let (lost, title, body) = held.not_run()?;
        Some(Self { lost: Some(lost), ..Self::plain(Failure::new(title, body)) })
    }

    fn stopped() -> Self {
        Self::plain(stop::stopped())
    }

    /// Whether it ended because someone asked it to, rather than failing.
    pub fn is_stopped(&self) -> bool {
        self.failure.message == stop::STOPPED
    }
}

/// Runs `sql` on the console, keeping the first `keep` rows (all with `None`)
/// and counting the rest.
pub async fn run(console: &mut Console, sql: &str, keep: Option<usize>) -> Result<Outcome, QueryError> {
    let started = Instant::now();
    let result = console.connection.run(sql, keep).await;
    console.used = Instant::now();
    if result.as_ref().is_err_and(|error| error.over) {
        console.ran("ROLLBACK", 0);
    }
    let mut outcome = result?;
    let elapsed = started.elapsed();
    outcome.elapsed = elapsed;
    outcome.more.iter_mut().for_each(|result| result.elapsed = elapsed);
    Ok(outcome)
}

/// [`run`], which `stop` can end early. A statement that fails once it's been
/// asked to stop has stopped: the server's own words for that differ by database.
pub async fn run_stoppable(
    console: &mut Console,
    sql: &str,
    keep: Option<usize>,
    stop: &Stop,
) -> Result<Outcome, QueryError> {
    if !stop.watch(console.connection.target()).await {
        return Err(QueryError::stopped());
    }
    let result = run(console, sql, keep).await;
    let asked = stop.was_asked();
    stop.done().await;
    match result {
        Err(_) if asked => Err(QueryError::stopped()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::TestPool;
    use crate::model::{Draft, Driver};

    async fn sqlite_console() -> (tempfile::TempDir, Session, Console) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("q.sqlite3");
        crate::sample::create_sqlite(&path, 25).await.unwrap();
        let mut d = Draft::new();
        d.set_driver(Driver::Sqlite);
        d.path = path.display().to_string();
        let (session, _) = crate::db::open(&d.to_config(false).unwrap(), None).await.unwrap();
        let console = session.console().await.unwrap();
        (dir, session, console)
    }

    #[tokio::test]
    async fn rows_come_back_as_text_with_columns_and_totals() {
        let (_dir, _session, mut console) = sqlite_console().await;
        let out = run(
            &mut console,
            "select id, name, mrr, notes, x'00ff' as raw from customers order by id",
            Some(10),
        )
        .await
        .unwrap();
        assert_eq!(out.columns, ["id", "name", "mrr", "notes", "raw"]);
        assert_eq!((out.total, out.rows.len()), (25, 10));
        assert_eq!(out.rows[0][0].as_deref(), Some("1"));
        assert_eq!(out.rows[0][3], None);
        assert_eq!(out.rows[0][4].as_deref(), Some("X'00FF'"));
    }

    #[tokio::test]
    async fn writes_report_rows_affected_and_the_console_keeps_its_transaction() {
        let (_dir, session, mut console) = sqlite_console().await;
        run(&mut console, "begin", None).await.unwrap();
        let out = run(&mut console, "update plans set seats = 99", None).await.unwrap();
        assert_eq!((out.affected, out.total), (3, 0));
        // Not committed: another connection still sees the old values.
        let Some(TestPool::Sqlite(pool)) = session.driver().test_pool() else { unreachable!() };
        let seats: i64 =
            sqlx::query_scalar("select seats from plans where id = 1").fetch_one(pool).await.unwrap();
        assert_eq!(seats, 3);
        run(&mut console, "rollback", None).await.unwrap();
    }

    #[tokio::test]
    async fn sql_mistakes_are_fixable_and_broken_constraints_arent() {
        let (_dir, _session, mut console) = sqlite_console().await;
        for sql in ["selct 1", "select nope from customers", "select * from nowhere"] {
            assert!(run(&mut console, sql, None).await.unwrap_err().fixable, "{sql}");
        }
        let err = run(&mut console, "insert into plans (id, name, monthly_price) values (1, 'x', 1)", None)
            .await
            .unwrap_err();
        assert!(!err.fixable, "{err:?}");
    }

    #[tokio::test]
    async fn sqlite_errors_point_at_the_token() {
        let (_dir, _session, mut console) = sqlite_console().await;
        let sql = "select id\nfrom customers\nwhere id = 1\nlimt 5";
        let err = run(&mut console, sql, None).await.unwrap_err();
        assert_eq!(err.position, Some(sql.find("limt").unwrap()), "{err:?}");
    }
}
