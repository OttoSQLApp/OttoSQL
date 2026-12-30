//! What's asked of a server, who asks it, and how the reading side is kept to reading.
//!
//! Every question has all of it: the user and password in its headers, the settings in its
//! address, the SQL alone in its body and just as it was written.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use hyper::body::Frame;
use hyper::header::{CONTENT_LENGTH, HeaderValue, USER_AGENT};
use hyper::{Method, Request, Uri};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioTimer};
use rustls::RootCertStore;
use tokio::sync::OnceCell;

use super::answer::{Answer, FORMAT, Part};
use super::line::Line;
use super::said::{Said, Trouble, took_too_long};
use super::stop::{Going, Running};
use super::way::Way;
use super::{Address, words};
use crate::db::browse::Row;
use crate::db::driver::Target as _;
use crate::db::query::Outcome;
use crate::db::stop::{Stop, stopped};
use crate::db::too_old::TooOld;
use crate::db::{Failure, NOT_CONFIRMED, ONLY_READS};
use crate::model::is_clickhouse_cloud;

/// How long a connection waits for the next question. The servers' own limits are 10 s and
/// more: one asked for just as it's closed would be lost.
pub(super) const IDLE: Duration = Duration::from_secs(5);

const WHO: &str = "SELECT version(), currentDatabase(), getSetting('readonly'), \
                   getSetting('format_tsv_null_representation')";
const READS_ONLY: &str = "SELECT getSetting('readonly')";
/// How a missing value is asked to be written: nothing else in a table is.
const NULL: &str = "\\N";

/// What's set for every question, where the login takes settings, over what its own say.
pub(super) const SETTINGS: [(&str, &str); 4] = [
    ("format_tsv_null_representation", NULL),
    ("output_format_tsv_crlf_end_of_line", "0"),
    // One that only reads needn't go on once nobody's there for its rows.
    ("cancel_http_readonly_queries_on_client_close", "1"),
    // 26.3 reads a number's text a quick way unless it's told, one step off for 1.14, so the row
    // a number's shown in wasn't found by it. The newer ones do this by themselves (29 Dec 2026).
    ("precise_float_parsing", "1"),
];

/// What goes with a question, past its SQL.
#[derive(Clone, Copy, Default)]
pub(super) struct With<'a> {
    /// What's best set for it. A login that takes no settings does without.
    pub settings: &'a [(&'a str, &'a str)],
    /// What the query itself set ([`words::own_settings`]), which none of the app's gives way to.
    pub own: &'a [words::Setting],
    /// What `{p1:String}`, `{p2:String}` and so on in it are, in order.
    pub params: &'a [&'a str],
    /// It may only read, whoever asks it. On the reading side it is so anyway.
    pub reads: bool,
    pub on: Option<Kept<'a>>,
    /// The connection it goes down, when it can't be any there is.
    pub line: Option<&'a Line>,
}

/// What a query tab has set, which the server keeps under a name for the next question.
#[derive(Clone, Copy)]
pub(super) struct Kept<'a> {
    pub id: &'a str,
    /// Not there until this question.
    pub begins: bool,
    /// How many seconds it's kept for after each.
    pub lasts: u32,
    /// Whether it takes settings with a question: not after someone's `SET readonly = 1`.
    pub settings: bool,
    /// Whether it's over once this is answered.
    pub ends: bool,
}

/// A server, as one login. Clones share its connections.
#[derive(Clone)]
pub(super) struct Server {
    at: Arc<At>,
    /// On the reading side: set once the server has said that what comes from here only reads.
    reads: Option<Arc<OnceCell<()>>>,
}

struct At {
    address: Address,
    origin: String,
    way: Way,
    client: Client<Way, Asked>,
    user: HeaderValue,
    password: HeaderValue,
    login: Login,
    /// For how many seconds a deleted table can be brought back: asked the first time a table is
    /// opened, as it's the same for all of them.
    keeps_deleted: OnceCell<Option<u64>>,
    /// Someone else's changes that failed along with one of ours, by their table and name, and
    /// when: they may be fine without it.
    doubted: Mutex<HashMap<[String; 3], String>>,
}

/// What a login turns out to be.
#[derive(Clone, Debug)]
pub(super) struct Login {
    pub version: String,
    /// Where its tables are looked for.
    pub database: String,
    pub may: May,
    /// Whether it takes settings with a question. One that's read-only by the server's own
    /// word doesn't.
    pub settings: bool,
    null: String,
}

/// What a request says: SQL, and after an INSERT's the rows it takes.
pub(super) struct Asked {
    parts: VecDeque<(Bytes, u64)>,
    /// How many bytes there are still to go.
    left: u64,
    /// How many of the rows have gone.
    gone: Arc<AtomicU64>,
}

impl Asked {
    fn sql(sql: &str) -> Self {
        Self::with_rows(sql, Vec::new(), Arc::default())
    }

    /// `rows`: some at a time, and how many. What of them has gone is counted in `gone`.
    pub(super) fn with_rows(sql: &str, rows: Vec<(Bytes, u64)>, gone: Arc<AtomicU64>) -> Self {
        let mut parts = VecDeque::from(rows);
        parts.push_front((Bytes::copy_from_slice(sql.as_bytes()), 0));
        parts.retain(|(part, _)| !part.is_empty());
        let left = parts.iter().map(|(part, _)| part.len() as u64).sum();
        Self { parts, left, gone }
    }
}

impl hyper::body::Body for Asked {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        let Some((part, rows)) = self.parts.pop_front() else { return Poll::Ready(None) };
        self.left -= part.len() as u64;
        self.gone.fetch_add(rows, Ordering::Relaxed);
        Poll::Ready(Some(Ok(Frame::data(part))))
    }

    fn is_end_stream(&self) -> bool {
        self.parts.is_empty()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        hyper::body::SizeHint::with_exact(self.left)
    }
}

/// ClickHouse's `readonly`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum May {
    /// 0: whatever the user has the rights to.
    Change,
    /// 1: only read, with no setting of its own but this one.
    Read,
    /// 2: only read, but with settings, and not this one.
    ReadWithSettings,
}

impl Server {
    /// Signs in, and finds out what the login may do. `roots`: whose certificates are trusted.
    pub(super) async fn open(address: Address, roots: RootCertStore) -> Result<Self, Failure> {
        let limit = address.patience();
        let mut at = At::new(address, roots)?;
        match tokio::time::timeout(limit, at.sign_in()).await {
            Ok(Ok(())) => Ok(Self { at: Arc::new(at), reads: None }),
            Ok(Err(trouble)) => Err(trouble.connecting(&at.address)),
            Err(_) => Err(took_too_long(&at.address, limit)),
        }
    }

    /// Remembers that a change to a table failed at `time`, along with one of ours.
    pub(super) fn doubt(&self, database: &str, table: &str, id: &str, time: String) {
        let key = [database, table, id].map(str::to_owned);
        self.at.doubted.lock().unwrap_or_else(PoisonError::into_inner).insert(key, time);
    }

    pub(super) fn doubted(&self, database: &str, table: &str, id: &str) -> Option<String> {
        let key = [database, table, id].map(str::to_owned);
        self.at.doubted.lock().unwrap_or_else(PoisonError::into_inner).get(&key).cloned()
    }

    pub(super) fn keeps_deleted(&self) -> &OnceCell<Option<u64>> {
        &self.at.keeps_deleted
    }

    pub(super) fn login(&self) -> &Login {
        &self.at.login
    }

    /// The same, for what may only read (AI-11).
    pub(super) fn reader(&self) -> Self {
        Self { at: self.at.clone(), reads: Some(Arc::default()) }
    }

    /// A connection for what has to reach the same server each time ([`Line`]). It's made once
    /// something's asked.
    pub(super) fn line(&self) -> Line {
        Line::new(self.at.way.clone())
    }

    /// Whether it's a service that sleeps when nobody uses it, and costs money while it's awake.
    pub(super) fn sleeps(&self) -> bool {
        is_clickhouse_cloud(&self.at.address.host)
    }

    /// Whether the server can be reached now, on a connection made for this. Over SSH there's
    /// always one to be made, to this computer, so it has to answer too.
    pub(super) async fn reaches(&self) -> bool {
        let there = async {
            let fresh = client(self.at.way.clone());
            let asked = self
                .at
                .send(
                    Over::Pool(&fresh),
                    "SELECT 1",
                    Asked::sql("SELECT 1"),
                    &self.at.with(false, &With::default()),
                )
                .await;
            // Whatever it says, it's there.
            matches!(asked, Ok(_) | Err(Trouble::Said(_)))
        };
        tokio::time::timeout(self.at.address.patience(), there).await.unwrap_or(false)
    }

    /// [`Server::ask_with`] nothing but the SQL.
    #[cfg(test)]
    pub(super) async fn ask(
        &self,
        sql: &str,
        keep: Option<usize>,
        stop: Option<&Stop>,
    ) -> Result<Outcome, Trouble> {
        self.ask_with(sql, With::default(), keep, stop).await
    }

    /// Asks `sql`, and gives what comes of it: the first `keep` rows, all with `None`, and how
    /// many there were.
    pub(super) async fn ask_with(
        &self,
        sql: &str,
        with: With<'_>,
        keep: Option<usize>,
        stop: Option<&Stop>,
    ) -> Result<Outcome, Trouble> {
        let began = Instant::now();
        let running = Running::on(self);
        if let Some(stop) = stop
            && !stop.watch(running.clone()).await
        {
            return Err(stopped().into());
        }
        let going = Going::on(running);
        let done = self.whole(sql, with, &going.0.id, keep).await;
        // Before the Stop that may be on its way is waited for: it goes on asking until then.
        going.0.over();
        if let Some(stop) = stop {
            stop.done().await;
        }
        match done {
            Ok(outcome) => Ok(Outcome { elapsed: began.elapsed(), ..outcome }),
            Err(Trouble::Said(said)) if said.stopped() && stop.is_some_and(Stop::was_asked) => {
                Err(stopped().into())
            }
            Err(other) => Err(other),
        }
    }

    /// The same under the name `id`, which is what stops it.
    pub(super) async fn whole(
        &self,
        sql: &str,
        with: With<'_>,
        id: &str,
        keep: Option<usize>,
    ) -> Result<Outcome, Trouble> {
        self.read_whole(sql, with, id, keep).await.map_err(|trouble| match trouble {
            Trouble::Said(said) => {
                // Past its end, when what's missing would have come next.
                let position = said.position.map(|at| at.min(sql.trim_end().len()));
                Trouble::Said(Said { position, ..said })
            }
            other => other,
        })
    }

    async fn read_whole(
        &self,
        sql: &str,
        with: With<'_>,
        id: &str,
        keep: Option<usize>,
    ) -> Result<Outcome, Trouble> {
        let mut answer = self.start(sql, with, id).await?;
        let named = |answer: &Answer| Outcome {
            columns: answer.columns().to_vec(),
            types: answer.types().to_vec(),
            ..Outcome::default()
        };
        let (mut parts, mut now) = (Vec::new(), named(&answer));
        while let Some(part) = answer.next().await? {
            match part {
                Part::Row(row) => {
                    now.total += 1;
                    if keep.is_none_or(|keep| now.rows.len() < keep) {
                        now.rows.push(row);
                    }
                }
                Part::About => parts.push(std::mem::replace(&mut now, named(&answer))),
            }
        }
        parts.push(now);
        if let Some(line) = with.line {
            line.is_free();
        }
        let mut parts = parts.into_iter();
        let first = parts.next().unwrap_or_default();
        // A SELECT writes nothing, whatever it says.
        let affected = if first.columns.is_empty() { answer.written() } else { 0 };
        Ok(Outcome { affected, more: parts.collect(), ..first })
    }

    /// Asks `sql` under the name `id`, and gives its rows as they come. On the reading side only
    /// what reads, and only once the server has said nothing else would do anything.
    pub(super) async fn start(&self, sql: &str, with: With<'_>, id: &str) -> Result<Answer, Trouble> {
        let reads = self.reads.is_some() || with.reads;
        if reads && !words::reads(sql) {
            return Err(Failure::plain(ONLY_READS).into());
        }
        if let Some(confirmed) = &self.reads {
            confirmed.get_or_try_init(|| self.at.confirm()).await?;
        }
        let over = with.line.map_or(Over::Pool(&self.at.client), Over::Line);
        let mut with = self.at.with(reads, &with);
        with.push(("query_id".into(), id.into()));
        self.at.send(over, sql, Asked::sql(sql), &with).await
    }

    /// Runs an INSERT under the name `id` with the rows that come after it, all in one go.
    pub(super) async fn fill(
        &self,
        sql: &str,
        rows: Vec<(Bytes, u64)>,
        gone: Arc<AtomicU64>,
        settings: &[(&str, &str)],
        id: &str,
    ) -> Result<(), Trouble> {
        if self.reads.is_some() {
            return Err(Failure::plain(ONLY_READS).into());
        }
        let mut with = self.at.with(false, &With { settings, ..With::default() });
        with.push(("query_id".into(), id.into()));
        let pool = Over::Pool(&self.at.client);
        let mut answer = self.at.send(pool, sql, Asked::with_rows(sql, rows, gone), &with).await?;
        while answer.next().await?.is_some() {}
        Ok(())
    }

    /// For the tests alone: what the reading side would have the server refuse, if it weren't
    /// refused here first.
    #[cfg(test)]
    pub(super) async fn ask_whatever_it_is(&self, sql: &str) -> Result<(), Trouble> {
        self.at.first_row(&self.at.client, sql, self.reads.is_some()).await.map(drop)
    }

    /// Tells the server to stop a query, by its name. False when it knows of none: `anew`, on a
    /// new connection, which may be to another of the servers behind the address. Each knows only
    /// of its own.
    ///
    /// The one thing asked past [`Server::start`]: it's no question of anybody's, and a query
    /// of the reading side has to be stopped too. The name is always one of [`Running`]'s own.
    pub(super) async fn kill(&self, id: &str, anew: bool) -> Result<bool, Trouble> {
        debug_assert!(uuid::Uuid::parse_str(id).is_ok());
        let sql = format!("KILL QUERY WHERE query_id = '{id}'");
        let new = anew.then(|| client(self.at.way.clone()));
        match self.at.first_row(new.as_ref().unwrap_or(&self.at.client), &sql, false).await {
            Ok(row) => Ok(row.is_some()),
            Err(Trouble::Said(said)) if said.name == "NOTHING_TO_KILL" => Ok(false),
            Err(other) => Err(other),
        }
    }
}

/// What a question goes down.
#[derive(Clone, Copy)]
enum Over<'a> {
    /// Whichever connection is free, or a new one.
    Pool(&'a Client<Way, Asked>),
    Line(&'a Line),
}

fn client(way: Way) -> Client<Way, Asked> {
    Client::builder(TokioExecutor::new()).pool_timer(TokioTimer::new()).pool_idle_timeout(IDLE).build(way)
}

impl At {
    fn new(address: Address, roots: RootCertStore) -> Result<Self, Failure> {
        let way = Way::to(&address, roots)?;
        let secret = |what: &str, value: &str| {
            let mut value = HeaderValue::from_bytes(value.as_bytes()).map_err(|_| {
                Failure::new(
                    format!("The {what} has a character that can't be sent"),
                    "It may have been pasted with a line break.",
                )
            })?;
            value.set_sensitive(true);
            Ok::<_, Failure>(value)
        };
        let user = secret("user name", if address.user.is_empty() { "default" } else { &address.user })?;
        Ok(Self {
            origin: address.origin(),
            client: client(way.clone()),
            way,
            user,
            password: secret("password", &address.password)?,
            login: Login {
                version: String::new(),
                database: String::new(),
                may: May::Change,
                settings: true,
                null: NULL.to_owned(),
            },
            keeps_deleted: OnceCell::new(),
            doubted: Mutex::default(),
            address,
        })
    }

    async fn sign_in(&mut self) -> Result<(), Trouble> {
        let first = match self.first_row(&self.client, WHO, false).await {
            Err(Trouble::Said(said)) if said.takes_no_settings() => {
                self.login.settings = false;
                self.first_row(&self.client, WHO, false).await
            }
            other => other,
        };
        let row = match first {
            Ok(row) => row.unwrap_or_default(),
            // One too old to be asked that can still say how old.
            Err(Trouble::Said(said)) if !said.about_the_login() => {
                self.login.settings = false;
                let version = self.first_row(&self.client, "SELECT version()", false).await.ok().flatten();
                let version = version.and_then(|row| row.into_iter().next().flatten());
                let old = version.and_then(|v| TooOld::is(&format!("ClickHouse {v}")));
                return Err(old.map_or(Trouble::Said(said), |old| old.failure().into()));
            }
            Err(other) => return Err(other),
        };
        let mut row = row.into_iter().map(|value| value.map(String::from).unwrap_or_default());
        let mut next = || row.next().unwrap_or_default();
        (self.login.version, self.login.database) = (next(), next());
        if let Some(old) = TooOld::is(&format!("ClickHouse {}", self.login.version)) {
            return Err(old.failure().into());
        }
        self.login.may = match next().as_str() {
            "0" => May::Change,
            "1" => May::Read,
            "2" => May::ReadWithSettings,
            _ => return Err(Failure::plain("The server's answer couldn't be read.").into()),
        };
        // What it was when nothing could be set: its own null is this login's.
        self.login.null = next();
        Ok(())
    }

    /// What goes with a question in its address; `reading`, that it may only read.
    fn with<'a>(&'a self, reading: bool, with: &With<'a>) -> Vec<(Cow<'a, str>, Cow<'a, str>)> {
        let mut all: Vec<(Cow<str>, Cow<str>)> = vec![("default_format".into(), FORMAT.into())];
        match &with.on {
            // Which database it's in is one of the things kept.
            Some(on) => {
                all.push(("session_id".into(), on.id.into()));
                all.push(("session_timeout".into(), on.lasts.to_string().into()));
                if !on.begins {
                    // Rather than a new one with nothing set.
                    all.push(("session_check".into(), "1".into()));
                }
                if on.ends {
                    all.push(("close_session".into(), "1".into()));
                }
            }
            None if self.address.database.is_empty() => {}
            None => all.push(("database".into(), self.address.database.as_str().into())),
        }
        if self.login.settings && with.on.as_ref().is_none_or(|on| on.settings) {
            // The last of a name is the one that counts, so these come first, and whether it only
            // reads at the very end.
            let own = with.own.iter().filter(|(name, _)| name != "readonly");
            all.extend(own.map(|(n, v)| (Cow::from(n.as_str()), Cow::from(v.as_str()))));
            all.extend(SETTINGS.iter().chain(with.settings).map(|(n, v)| (Cow::from(*n), Cow::from(*v))));
        }
        for (at, value) in with.params.iter().enumerate() {
            all.push((format!("param_p{}", at + 1).into(), escaped(value).into()));
        }
        if reading && self.login.may != May::ReadWithSettings {
            all.push(("readonly".into(), "1".into()));
        }
        all
    }

    /// Has the server say that what's sent from the reading side only reads. Something on the
    /// way to it could have dropped the setting. Asked again until it's said so once.
    async fn confirm(&self) -> Result<(), Trouble> {
        let wanted = if self.login.may == May::ReadWithSettings { "2" } else { "1" };
        match self.first_row(&self.client, READS_ONLY, true).await {
            Ok(Some(row)) if row.first().is_some_and(|v| v.as_deref() == Some(wanted)) => Ok(()),
            Ok(_) => Err(Failure::plain(NOT_CONFIRMED).into()),
            Err(Trouble::Said(said)) => Err(Failure::new(NOT_CONFIRMED, said.message).into()),
            Err(other) => Err(other),
        }
    }

    /// The first row of a question of the driver's own.
    async fn first_row(
        &self,
        client: &Client<Way, Asked>,
        sql: &str,
        reading: bool,
    ) -> Result<Option<Row>, Trouble> {
        let with = self.with(reading, &With::default());
        let mut answer = self.send(Over::Pool(client), sql, Asked::sql(sql), &with).await?;
        let mut first = None;
        // To its end, as it can still fail, and the connection's kept for the next.
        while let Some(part) = answer.next().await? {
            if let (Part::Row(row), None) = (part, &first) {
                first = Some(row);
            }
        }
        Ok(first)
    }

    async fn send(
        &self,
        over: Over<'_>,
        sql: &str,
        asked: Asked,
        with: &[(Cow<'_, str>, Cow<'_, str>)],
    ) -> Result<Answer, Trouble> {
        let with: Vec<_> = with.iter().map(|(name, value)| format!("{name}={}", encoded(value))).collect();
        let to: Uri = format!("{}/?{}", self.origin, with.join("&")).parse().map_err(|_| {
            Failure::new(
                format!("“{}” isn't a host's name", self.address.host),
                "Enter the name or address alone, without https:// or a port.",
            )
        })?;
        let request = Request::builder()
            .method(Method::POST)
            .uri(to)
            .header(USER_AGENT, crate::APP_NAME)
            // Said for nothing at all too, which the server has its own words for.
            .header(CONTENT_LENGTH, asked.left)
            .header("X-ClickHouse-User", &self.user)
            .header("X-ClickHouse-Key", &self.password)
            .body(asked)
            .map_err(|e| Failure::plain(format!("The question couldn't be put together: {e}")))?;
        let response = match over {
            Over::Pool(client) => client.request(request).await.map_err(|e| Trouble::from_http(&e))?,
            Over::Line(line) => line.send(request).await?,
        };
        Answer::begin(response, sql, &self.login.null).await
    }
}

/// A parameter as the server reads one: as a value in its tab-separated rows.
fn escaped(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            other => out.push(other),
        }
    }
    out
}

/// As an address has it: `a b` as `a%20b`.
fn encoded(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(byte.into()),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}
