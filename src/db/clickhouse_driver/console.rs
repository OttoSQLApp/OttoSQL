//! A query tab. Over HTTP each question is on its own, so what a tab has set (`SET`, `USE`,
//! temporary tables) the server keeps under a name, a session, which every question of the
//! tab's says.
//!
//! One is begun with the first statement that isn't sure to only read. Behind some addresses
//! there are several servers, each with sessions of its own ([`Line`]), and a tab that has set
//! nothing needn't find the same one again. One that has goes back to the server its session's
//! on: another says it has none by that name, and does nothing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;

use super::line::Line;
use super::said::{Said, Trouble};
use super::server::{Kept, SETTINGS, Server, With};
use super::stop::{Going, Running};
use super::words;
use crate::db::Failure;
use crate::db::dialect::Dialect;
use crate::db::driver::{Connection, Leads, Target};
use crate::db::held::Held;
use crate::db::query::{ANSWER_LIMIT, Outcome, QueryError};

/// How long the server is asked to keep a session that's not heard from: the most it allows,
/// unless it's set up otherwise.
const LASTS: u32 = 3600;
/// How long after a tab was last used what it has set is still kept. A server that's paid for
/// while it's awake isn't kept so for good.
const KEPT_FOR: Duration = Duration::from_secs(8 * 3600);
/// How long to wait for a session to be free: a query that was let go of may still be ending.
const UNTIL_FREE: Duration = Duration::from_secs(3);
const BETWEEN: Duration = Duration::from_millis(50);
/// How long the server a session's on is looked for among those behind the address.
const UNTIL_FOUND: Duration = Duration::from_secs(10);
/// How many new connections look for it at once.
const AT_ONCE: usize = 3;
/// How long a tab is given to say whether what it has set is still there: finding its server can
/// take a while.
const UNTIL_ANSWERED: Duration = Duration::from_secs(15);
/// Says which of the servers behind an address it's asked of.
const WHICH: &str = "SELECT hostName()";

pub(super) struct ClickConsole {
    server: Server,
    tab: Arc<Tab>,
    /// The next run, when whoever would stop it has been given it already.
    next: Mutex<Option<Arc<Running>>>,
}

struct Tab {
    server: Server,
    /// `None` until something may have been set. Held while it's asked something, which the
    /// server takes one at a time.
    session: tokio::sync::Mutex<Option<Session>>,
}

struct Session {
    id: String,
    line: Line,
    /// The server it's on, by the name that one has for itself.
    host: String,
    /// The connection that's known to be to that one ([`Line::last`]).
    home: AtomicU64,
    lasts: u32,
    /// What's set in it, as far as what ran tells.
    held: Held,
    /// See [`Kept::settings`].
    settings: bool,
    used: Instant,
    /// Whether something keeps it from running out ([`keep`]).
    kept: bool,
}

/// How something's asked in a session.
#[derive(Clone, Copy)]
enum Asks<'a> {
    /// As a tab's run is, under the name `id`, keeping so many of its rows.
    Run { id: &'a str, keep: Option<usize> },
    /// To hear from it.
    Quietly,
    /// As the last thing that is.
    Ending,
}

impl Session {
    fn with(&self) -> With<'_> {
        With { on: Some(self.name(false)), line: Some(&self.line), ..With::default() }
    }

    fn name(&self, begins: bool) -> Kept<'_> {
        Kept { id: &self.id, begins, lasts: self.lasts, settings: self.settings, ends: false }
    }

    /// Asks the server it's on. That one's gone back to when a new connection was to another.
    async fn ask(&self, server: &Server, sql: &str, how: Asks<'_>) -> Result<Outcome, Trouble> {
        loop {
            match self.ask_here(server, sql, how).await {
                // Of the server that had it, that's the end of it. Another never did.
                Err(Trouble::Said(said)) if said.name == GONE => {
                    if self.home.load(Ordering::Relaxed) == self.line.last() || !self.find(server).await? {
                        return Err(Trouble::Said(said));
                    }
                }
                done => return done,
            }
        }
    }

    /// Asks whichever server its connection is to.
    async fn ask_here(&self, server: &Server, sql: &str, how: Asks<'_>) -> Result<Outcome, Trouble> {
        let with = self.with();
        match how {
            Asks::Run { id, keep } => server.whole(sql, with, id, keep).await,
            Asks::Quietly => server.ask_with(sql, with, Some(0), None).await,
            Asks::Ending => {
                let ends = Kept { ends: true, ..self.name(false) };
                server.ask_with(sql, With { on: Some(ends), ..with }, Some(0), None).await
            }
        }
    }

    /// Finds a connection to the server it's on. False when that one isn't among those reached.
    async fn find(&self, server: &Server) -> Result<bool, Trouble> {
        let at_home = || {
            self.home.store(self.line.last(), Ordering::Relaxed);
            Ok(true)
        };
        if which(server, &self.line).await? == self.host {
            return at_home();
        }
        let began = Instant::now();
        while began.elapsed() < UNTIL_FOUND {
            let mut tried: FuturesUnordered<_> = (0..AT_ONCE)
                .map(|_| async {
                    let line = server.line();
                    which(server, &line).await.map(|host| (host == self.host).then_some(line))
                })
                .collect();
            let mut trouble = None;
            while let Some(this) = tried.next().await {
                match this {
                    Ok(Some(line)) => {
                        self.line.switch_to(&line);
                        return at_home();
                    }
                    Ok(None) => {}
                    Err(why) => trouble = Some(why),
                }
            }
            if let Some(why) = trouble {
                return Err(why);
            }
        }
        Ok(false)
    }
}

/// The server at the end of `line`.
async fn which(server: &Server, line: &Line) -> Result<String, Trouble> {
    let with = With { line: Some(line), ..With::default() };
    server.ask_with(WHICH, with, Some(1), None).await.map(name_in)
}

/// The one value of an answer.
fn name_in(answer: Outcome) -> String {
    let value = answer.rows.into_iter().next().and_then(|row| row.into_iter().next().flatten());
    value.map(String::from).unwrap_or_default()
}

impl ClickConsole {
    pub(super) fn on(server: Server) -> Self {
        let tab = Tab { server: server.clone(), session: tokio::sync::Mutex::new(None) };
        Self { server, tab: Arc::new(tab), next: Mutex::new(None) }
    }
}

impl Tab {
    /// A new session, in the database the window's in. One doesn't stay in the database its
    /// first question names, so it's told.
    async fn begin(&self) -> Result<Session, Trouble> {
        let database = &self.server.login().database;
        let sql = format!("USE {}", Dialect::Clickhouse.quote(database));
        let mut session = Session {
            id: format!("ottosql-{}", uuid::Uuid::new_v4()),
            line: self.server.line(),
            host: String::new(),
            home: AtomicU64::new(0),
            lasts: LASTS,
            held: Held::default(),
            settings: true,
            used: Instant::now(),
            kept: false,
        };
        loop {
            let with = With { on: Some(session.name(true)), ..session.with() };
            match self.server.ask_with(WHICH, with, Some(1), None).await {
                Err(Trouble::Said(said)) if session.lasts == LASTS && said.name == TOO_LONG => {
                    session.lasts = most(&said).ok_or(Trouble::Said(said))?;
                }
                done => {
                    session.host = name_in(done?);
                    session.home = session.line.last().into();
                    return session.ask(&self.server, &sql, Asks::Quietly).await.map(|_| session);
                }
            }
        }
    }

    async fn run(
        self: &Arc<Self>,
        sql: &str,
        keep_rows: Option<usize>,
        id: &str,
    ) -> Result<Outcome, Trouble> {
        let mut session = self.session.lock().await;
        if session.is_none() && words::reads(sql) {
            return self.server.whole(sql, With::default(), id, keep_rows).await;
        }
        let (began, mut again) = (Instant::now(), false);
        loop {
            if session.is_none() {
                *session = Some(self.begin().await?);
            }
            // Just begun, if it wasn't there.
            let Some(its) = session.as_mut() else { continue };
            let said = match its.ask(&self.server, sql, Asks::Run { id, keep: keep_rows }).await {
                Ok(outcome) => {
                    its.held.ran(sql, 0, Dialect::Clickhouse);
                    its.used = Instant::now();
                    // One that sleeps isn't woken for it, which costs money and comes too late:
                    // what's set doesn't outlast the sleep.
                    if !its.held.is_empty() && !its.kept && !self.server.sleeps() {
                        its.kept = true;
                        tokio::spawn(keep(Arc::downgrade(self), Duration::from_secs(its.lasts.into()) / 2));
                    }
                    return Ok(outcome);
                }
                Err(Trouble::Said(said)) => said,
                Err(other) => return Err(other),
            };
            // None of these ran anything.
            match said.name.as_str() {
                LOCKED if began.elapsed() < UNTIL_FREE => tokio::time::sleep(BETWEEN).await,
                GONE if its.held.is_empty() && !again => (*session, again) = (None, true),
                GONE => return Err(lost().into()),
                _ if its.settings && said.refuses(&SETTINGS) => its.settings = false,
                _ => return Err(Trouble::Said(said)),
            }
        }
    }

    /// Whether what's set is still there. With nothing set, whether anything answers.
    async fn there(&self) -> bool {
        let mut session = self.session.lock().await;
        let asked = match session.as_ref() {
            // Something answers soon or nothing does. Only finding its server can take longer.
            Some(its) => {
                let here = its.ask_here(&self.server, "SELECT 1", Asks::Quietly);
                match tokio::time::timeout(ANSWER_LIMIT, here).await {
                    Err(_) => return false,
                    Ok(Err(Trouble::Said(said))) if said.name == GONE => {
                        its.ask(&self.server, "SELECT 1", Asks::Quietly).await
                    }
                    Ok(done) => done,
                }
            }
            None => self.server.ask_with("SELECT 1", With::default(), Some(0), None).await,
        };
        match asked {
            Err(Trouble::Said(said)) if said.name == GONE => {
                let nothing = session.as_ref().is_none_or(|its| its.held.is_empty());
                *session = None;
                nothing
            }
            // Whatever it says, it's there.
            Ok(_) | Err(Trouble::Said(_)) => true,
            Err(_) => false,
        }
    }
}

const TOO_LONG: &str = "INVALID_SESSION_TIMEOUT";
const LOCKED: &str = "SESSION_IS_LOCKED";
const GONE: &str = "SESSION_NOT_FOUND";

/// `Session timeout '3600' is larger than max_session_timeout: 600.`
fn most(said: &Said) -> Option<u32> {
    let (_, after) = said.message.split_once("max_session_timeout: ")?;
    after.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok().filter(|most| (1..LASTS).contains(most))
}

/// What's said when the server no longer has what a tab set. The tab says which things those
/// were.
fn lost() -> Failure {
    Failure {
        broken: true,
        ..Failure::new("The server no longer has what this tab had set", "It may have been restarted")
    }
}

/// Has the server go on keeping what a tab has set, for as long as the tab's open and was used
/// not too long ago.
async fn keep(tab: Weak<Tab>, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let Some(tab) = tab.upgrade() else { return };
        // Running something: that counts.
        let Ok(mut session) = tab.session.try_lock() else { continue };
        let Some(its) = session.as_mut() else { return };
        if its.held.is_empty() || its.used.elapsed() > KEPT_FOR {
            its.kept = false;
            return;
        }
        // One that's gone is found out about by the next run.
        if let Err(Trouble::Said(said)) = its.ask(&tab.server, "SELECT 1", Asks::Quietly).await
            && said.name == GONE
        {
            its.kept = false;
            return;
        }
    }
}

/// The server's told it can let go of what the tab had set, such as its temporary tables.
impl Drop for Tab {
    fn drop(&mut self) {
        let Some(its) = self.session.get_mut().take() else { return };
        let server = self.server.clone();
        if let Ok(here) = tokio::runtime::Handle::try_current() {
            here.spawn(async move {
                let _ = its.ask(&server, "SELECT 1", Asks::Ending).await;
            });
        }
    }
}

impl Connection for ClickConsole {
    fn run<'a>(
        &'a mut self,
        sql: &'a str,
        keep: Option<usize>,
    ) -> BoxFuture<'a, Result<Outcome, QueryError>> {
        Box::pin(async move {
            let next = self.next.lock().unwrap_or_else(PoisonError::into_inner).take();
            let going = Going::on(next.unwrap_or_else(|| Running::on(&self.server)));
            let done = self.tab.run(sql, keep, &going.0.id).await;
            going.0.over();
            done.map_err(|trouble| query_error(trouble, sql))
        })
    }

    fn answers(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(self.tab.there())
    }

    fn answers_within(&self) -> Duration {
        UNTIL_ANSWERED
    }

    /// A database is all there is to look in, and that's the window's.
    fn follow_schema<'a>(&'a mut self, _schema: Option<&'a str>) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(async { Ok(()) })
    }

    fn leads_to(&mut self) -> BoxFuture<'_, Result<Leads, Failure>> {
        Box::pin(async { Ok(Leads::Elsewhere) })
    }

    fn target(&self) -> Arc<dyn Target> {
        let now = Running::on(&self.server);
        *self.next.lock().unwrap_or_else(PoisonError::into_inner) = Some(now.clone());
        now
    }
}

fn query_error(trouble: Trouble, sql: &str) -> QueryError {
    let Trouble::Said(said) = trouble else { return QueryError::plain(trouble.into_failure()) };
    let hint = match said.name.as_str() {
        "UNKNOWN_TABLE" => Some("Check the table name and the database it's in."),
        "UNKNOWN_IDENTIFIER" | "NO_SUCH_COLUMN_IN_TABLE" | "THERE_IS_NO_COLUMN" => {
            Some("Check the column name.")
        }
        _ => None,
    };
    let named = matches!(said.name.as_str(), "UNKNOWN_TABLE" | "UNKNOWN_IDENTIFIER" | "UNKNOWN_FUNCTION");
    let position = said.position.or_else(|| words::place_of(sql, quoted(&said.message).filter(|_| named)?));
    QueryError {
        position,
        fixable: said.fixable(),
        ..QueryError::plain(Failure { hint: hint.map(str::to_owned), ..Failure::plain(said.message) })
    }
}

/// The first name a message has in quotes: ``Unknown expression identifier `foo` ``.
fn quoted(message: &str) -> Option<&str> {
    let start = message.find(['`', '\''])?;
    let quote = message[start..].chars().next()?;
    let inside = &message[start + 1..];
    Some(&inside[..inside.find(quote)?]).filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_run_says_where_when_the_server_names_what_it_was() {
        let error = |text: &str, sql: &str| {
            let said = Said::read(&format!("Code: 1. DB::Exception: {text}")).unwrap();
            query_error(Trouble::Said(said), sql)
        };
        let sql = "SELECT 'foo', -- foo\n  foobar, foo FROM t";
        let unknown =
            error("Unknown expression identifier `foo` in scope SELECT foo. (UNKNOWN_IDENTIFIER)", sql);
        assert_eq!(unknown.position, sql.rfind("foo"));
        assert_eq!(unknown.failure.hint.as_deref(), Some("Check the column name."));
        assert!(unknown.fixable && !unknown.failure.broken);
        let sql = "SELECT * FROM shop.orders";
        let gone =
            "Unknown table expression identifier 'shop.orders'. Maybe you meant shop.order? (UNKNOWN_TABLE)";
        assert_eq!(error(gone, sql).position, Some(14));
        assert_eq!(
            error("Function with name `summ` does not exist. (UNKNOWN_FUNCTION)", "SELECT summ(1)").position,
            Some(7)
        );
        // What it has in quotes needn't be in what was asked.
        assert_eq!(error("Cannot parse 'foo'. (CANNOT_PARSE_TEXT)", "SELECT foo").position, None);
        assert_eq!(
            error("Unknown expression identifier `x`. (UNKNOWN_IDENTIFIER)", "SELECT 1").position,
            None
        );
    }

    #[test]
    fn how_long_a_server_keeps_a_session_is_read_from_what_it_says() {
        let said = |text: &str| Said::unread(text);
        let refused = "Session timeout '3600' is larger than max_session_timeout: 600. Maximum session timeout could be modified in configuration file.";
        assert_eq!(most(&said(refused)), Some(600));
        for other in ["", "max_session_timeout: ", "max_session_timeout: 0", "max_session_timeout: 99999"] {
            assert_eq!(most(&said(other)), None, "{other}");
        }
    }
}
