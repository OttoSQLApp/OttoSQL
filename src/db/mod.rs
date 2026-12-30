//! Talking to databases: the test handshake, opening a session, and turning
//! driver errors into something a person can act on.

pub mod alter;
pub mod browse;
pub mod bytes;
pub mod can;
pub(crate) mod catalog;
pub mod check;
pub mod clause;
mod clickhouse_driver;
pub mod dialect;
pub(crate) mod driver;
mod duckdb_driver;
pub mod export;
pub mod held;
pub mod import;
mod mysql_sign_in;
pub mod query;
pub mod relations;
pub mod routines;
mod sqlx_driver;
pub mod stop;
pub mod stored;
pub mod structure;
pub mod tables;
mod too_old;
mod tunnel;
pub mod values;
pub mod write;

use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx::Connection as _;
use sqlx::Row as _;
use sqlx::mysql::{MySqlConnectOptions, MySqlDatabaseError, MySqlPool, MySqlPoolOptions, MySqlSslMode};
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPool, PgPoolOptions, PgSslMode};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool, SqlitePoolOptions};

use self::can::Want;
pub(crate) use self::sqlx_driver::Pools;
use self::sqlx_driver::SqlxDriver;
use self::too_old::TooOld;
use self::tunnel::Tunnel;
use crate::model::{ConnectionConfig, Driver, MyTls, PgSsl, expand_home};

/// SQLite has no network round trip to wait on; this only bounds a locked file.
const SQLITE_TIMEOUT: Duration = Duration::from_secs(10);
/// Four for browsing, plus one a window keeps for its queries.
const POOL_SIZE: u32 = 5;
/// What a [`ReadOnly`] holds at once: as many as browsing has.
const READERS: u32 = 4;

/// What a successful handshake learned about the server.
#[derive(Clone, Debug, PartialEq)]
pub struct Probe {
    /// "PostgreSQL 16.4", "MySQL 8.0.36", "SQLite 3.46.0"
    pub server: String,
    /// Extra facts worth a glance, e.g. "12 tables" for a SQLite file.
    pub detail: Option<String>,
    /// The database a server put the connection on: the one asked for, or
    /// PostgreSQL's default, the user's name. None for a file.
    pub database: Option<String>,
    pub elapsed: Duration,
}

impl Probe {
    /// "PostgreSQL 16.4 · 12 ms"
    pub fn summary(&self) -> String {
        let ms = match self.elapsed.as_millis() {
            0 => "<1 ms".to_owned(),
            ms => format!("{ms} ms"),
        };
        match &self.detail {
            Some(detail) => format!("{} · {detail} · {ms}", self.server),
            None => format!("{} · {ms}", self.server),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub message: String,
    pub hint: Option<String>,
    /// The SSH server's key, when it's that that stopped the connection.
    pub host_key: Option<HostKey>,
    /// The connection failed, not what was asked of it: lost, reset, refused or
    /// timed out, or ended by the server. A window then checks whether the
    /// server can still be reached (CONN-15).
    pub broken: bool,
}

/// An SSH server's key that isn't the one known for it, to be trusted or not.
#[derive(Clone, Debug, PartialEq)]
pub struct HostKey {
    pub fingerprint: String,
    /// Another key was known for it, rather than none.
    pub changed: bool,
}

impl Failure {
    pub fn new(message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self { message: message.into(), hint: Some(hint.into()), host_key: None, broken: false }
    }

    pub fn plain(message: impl Into<String>) -> Self {
        Self { message: message.into(), hint: None, host_key: None, broken: false }
    }

    /// A database error in its own words: the server's message, marked broken
    /// when it ended the connection; or, when the server couldn't be talked to
    /// at all, said plainly, with how under it (CONN-15).
    pub(crate) fn of(err: &sqlx::Error) -> Self {
        match err {
            _ if pooler_refused(err) => Self::pooler(),
            sqlx::Error::Database(db) => Self { broken: connection_failed(err), ..Self::plain(db.message()) },
            other if connection_failed(other) => {
                Self { broken: true, ..Self::new(UNREACHED, other.to_string()) }
            }
            other => Self::plain(other.to_string()),
        }
    }

    /// The same failure, marked broken when `err` is the connection's.
    pub(crate) fn broken_by(self, err: &sqlx::Error) -> Self {
        Self { broken: connection_failed(err), ..self }
    }

    /// A connection pooler between OttoSQL and the database, which it can't
    /// work through yet: never a lost connection, as trying again won't help.
    pub(crate) fn pooler() -> Self {
        Self::new(
            POOLER,
            "Connect to the database directly instead: on Neon, the host name without “-pooler”.",
        )
    }
}

/// What's said when the server couldn't be talked to at all.
pub const UNREACHED: &str = "Couldn't reach the server";

/// What's said when a connection pooler stands between OttoSQL and the database.
pub const POOLER: &str = "OttoSQL can't connect through a connection pooler yet";

/// A connection asked for read-only that came back without it: something
/// between OttoSQL and PostgreSQL dropped the setting, as a connection pooler
/// told to ignore it does.
#[derive(Debug)]
struct PoolerDropped;

impl std::fmt::Display for PoolerDropped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server didn't keep the read-only setting asked for")
    }
}

impl std::error::Error for PoolerDropped {}

/// Whether `err` is a connection pooler's doing (tested with PgBouncer,
/// 2026-12-19). Browsing's connections ask PostgreSQL for read-only as they
/// connect (AI-11), which a pooler in transaction mode can't keep for them:
/// PgBouncer refuses any setting it doesn't track, or, told to, drops it
/// ([`PoolerDropped`]). One that passes it on but doesn't keep prepared
/// statements between transactions makes sqlx's own clash or go missing
/// (42P05, 26000). Refused, not worked around, until people ask (V1.md).
pub(crate) fn pooler_refused(err: &sqlx::Error) -> bool {
    match err {
        sqlx::Error::Configuration(e) => e.is::<PoolerDropped>(),
        sqlx::Error::Database(db) => {
            let message = db.message();
            message.starts_with("unsupported startup parameter")
                || (matches!(db.code().as_deref(), Some("42P05" | "26000")) && message.contains("\"sqlx_s_"))
        }
        _ => false,
    }
}

/// Whether the connection itself failed rather than the statement: lost,
/// reset, refused or timed out, or ended by the server (PostgreSQL's and
/// MySQL's connection errors, 08…; an operator or crash ending PostgreSQL's
/// session, 57P01–57P03; MySQL or MariaDB shutting down, 1053, or killing it, 1927).
/// Never a pooler's refusal, which another try won't change.
pub(crate) fn connection_failed(err: &sqlx::Error) -> bool {
    if pooler_refused(err) {
        return false;
    }
    match err {
        sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::Protocol(_)
        | sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::WorkerCrashed => true,
        sqlx::Error::Database(db) => {
            let code = db.code();
            let ended = code
                .as_deref()
                .is_some_and(|c| c.starts_with("08") || matches!(c, "57P01" | "57P02" | "57P03"));
            let mysql = db
                .try_downcast_ref::<MySqlDatabaseError>()
                .is_some_and(|e| matches!(e.number(), 1053 | 1927));
            ended || mysql
        }
        _ => false,
    }
}

/// A live connection pool, kept open while the connection shows as connected.
/// Cloning is cheap: clones share the same pool.
///
/// What's outside this module sees only what a session does, never how it holds
/// its connections (reports/DuckDB and more databases.md, step 1).
#[derive(Clone)]
pub struct Session {
    driver: Arc<dyn driver::Driver>,
    /// Made by [`Session::read_only`]: no console and no write may run on it,
    /// whatever asks (AI-11).
    read_only: bool,
}

impl From<Pools> for Session {
    fn from(pools: Pools) -> Self {
        let can = can::Can::of(pools.dialect());
        Session::on(pools, can)
    }
}

/// A session's own sqlx pool, for the tests against real servers, which set up and
/// check what's on a server apart from the code under test. Not for the app.
#[doc(hidden)]
pub enum TestPool<'a> {
    Postgres(&'a PgPool),
    Mysql(&'a MySqlPool),
    Sqlite(&'a SqlitePool),
}

/// What a connection opened read-only says to whoever tries to change something
/// (CONN-16), naming the box and the window it's in.
pub const READ_ONLY: &str = "This connection is read-only. Untick Read-only in Connections to edit.";

/// What one says whose login may only read, by the server's own word: nothing in the form
/// changes that.
pub const LOGIN_READS: &str = "The server lets this login only read. To edit, connect as another user.";

/// What one that can be changed says to an edit of a row, an import, or a change to a table
/// itself, where that alone can't be done (CONN-17): ClickHouse's tables, for now.
pub const NO_ROWS: &str = "OttoSQL can't edit this database's rows yet. Use a SQL tab for that.";
pub const NO_IMPORT: &str = "OttoSQL can't import into this database yet.";
pub const NO_TABLES: &str =
    "OttoSQL can't change this database's tables themselves yet. Use a SQL tab for that.";

impl Session {
    /// On connections made, and what can be done on them.
    fn on(pools: Pools, can: can::Can) -> Session {
        Session::over(SqlxDriver { pools, can })
    }

    fn over(driver: impl driver::Driver + 'static) -> Session {
        Session { driver: Arc::new(driver), read_only: false }
    }

    /// See [`TestPool`]. Never the read-only side's: `None` there, so it stays
    /// out of reach (AI-11).
    #[doc(hidden)]
    pub fn test_pool(&self) -> Option<TestPool<'_>> {
        if self.read_only {
            return None;
        }
        self.driver.test_pool()
    }
}

/// The server behind a MySQL or MariaDB connection, as its version says, which
/// may not be the one picked for it. MariaDB answers MySQL's protocol and most
/// of its SQL, with its own ways in places: a statement's time limit, and some
/// of what its catalog says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Flavor {
    #[default]
    Mysql,
    Mariadb,
}

impl Flavor {
    /// From the server's name as [`Probe::server`] gives it.
    fn of(server: &str) -> Flavor {
        if server.starts_with("MariaDB") { Flavor::Mariadb } else { Flavor::Mysql }
    }

    pub fn name(self) -> &'static str {
        match self {
            Flavor::Mysql => "MySQL",
            Flavor::Mariadb => "MariaDB",
        }
    }
}

impl Session {
    /// Its driver, which does the work (reports/DuckDB and more databases.md, step 1).
    pub(crate) fn driver(&self) -> &dyn driver::Driver {
        &*self.driver
    }

    /// What its database says about itself, through its driver (step 2).
    pub(crate) fn catalog(&self) -> &dyn catalog::Catalog {
        self.driver.catalog()
    }

    /// Fails on the read-only side: no console and no write runs on it, whatever
    /// asks, so a script there can't switch its connection back and write (AI-11;
    /// the shared suite found that it could, 23 Dec 2026).
    pub(crate) fn writable(&self) -> Result<(), Failure> {
        if self.read_only {
            return Err(Failure::plain(ONLY_READS));
        }
        Ok(())
    }

    /// Fails on a connection that doesn't take `what`, in the words the window uses,
    /// before a commit or an import asks the database (CONN-16). A query tab
    /// isn't stopped: its SQL is the person's own, and the database refuses it.
    pub(crate) fn takes(&self, what: Want) -> Result<(), Failure> {
        self.writable()?;
        self.refusal(what).map_or(Ok(()), |why| Err(Failure::plain(why)))
    }

    /// Why a connection doesn't take what someone would change; `None` when it does.
    pub fn refusal(&self, what: Want) -> Option<&'static str> {
        let can = self.can();
        match what {
            _ if can.allows(what) => None,
            _ if can.login_reads => Some(LOGIN_READS),
            _ if !can.change => Some(READ_ONLY),
            Want::Import => Some(NO_IMPORT),
            Want::Tables => Some(NO_TABLES),
            Want::Rows => Some(NO_ROWS),
        }
    }

    /// Whether the server takes a connection made now, with the pool's
    /// settings, at the first try, and let go: what a window asks when
    /// something failed as a lost connection does, or waits too long (CONN-15).
    pub async fn reaches(&self) -> bool {
        self.driver.reaches().await
    }

    pub async fn close(&self) {
        self.driver.close().await;
    }

    /// The same database on connections of their own that it won't let change
    /// anything. Nothing connects until it's used. Before anything runs on a
    /// connection the database has to confirm it's read-only; if it doesn't, that
    /// connection fails and nothing is read. Call it on the runtime.
    pub fn read_only(&self) -> ReadOnly {
        ReadOnly(Session { driver: self.driver.read_only(), read_only: true })
    }
}

/// Stops what still runs on the servers as the app ends, where that takes more than closing the
/// connections. `None` when there's nothing to stop.
pub fn end_all() -> Option<impl Future<Output = ()>> {
    clickhouse_driver::stop::end_all()
}

/// What's said of anything else that's asked of the read-only side.
const ONLY_READS: &str = "This connection only reads, so nothing that could change data runs on it.";
/// Of a connection there that isn't sure to be read-only, which nothing's read on.
const NOT_CONFIRMED: &str = "The database didn't confirm this connection is read-only.";

fn confirmed(read_only: bool) -> Result<(), sqlx::Error> {
    if read_only { Ok(()) } else { Err(sqlx::Error::Configuration(NOT_CONFIRMED.into())) }
}

/// A [`Session`] that can't change anything, which only [`Session::read_only`]
/// makes. Whatever takes one instead of a session has nothing to write with.
///
/// The Filters panel's guardrail (REQUIREMENTS.md AI-11) rests on this: all it
/// runs goes through one, Ask and ↩ alike. Make that stronger, never weaker.
///
/// Its connections stay in this module's reach: given a console or a write, a
/// script could switch one back to read-write (the shared suite found it, 23 Dec
/// 2026). Outside, nothing can reach them:
///
/// ```compile_fail,E0624
/// fn misuse(reader: &ottosql::db::ReadOnly) {
///     let _ = reader.as_session();
/// }
/// ```
#[derive(Clone)]
pub struct ReadOnly(Session);

impl ReadOnly {
    /// Its connections, for the reads in this module, each in a read-only
    /// transaction of its own. Never for a console or a write.
    pub(crate) fn as_session(&self) -> &Session {
        &self.0
    }

    /// How its database writes SQL.
    pub fn dialect(&self) -> dialect::Dialect {
        self.0.dialect()
    }

    pub async fn close(&self) {
        self.0.close().await;
    }
}

/// Runs the real handshake on a throwaway connection and reports what it found.
pub async fn test(cfg: &ConnectionConfig, password: Option<String>) -> Result<Probe, Failure> {
    test_with(cfg, password, None).await
}

/// [`test`], with the SSH password or key passphrase if it needs one.
pub async fn test_with(
    cfg: &ConnectionConfig,
    password: Option<String>,
    ssh_secret: Option<String>,
) -> Result<Probe, Failure> {
    preflight(cfg)?;
    let started = Instant::now();
    match cfg.driver {
        Driver::Duckdb => {
            let (session, probe) = open_duckdb(cfg, started).await?;
            session.close().await;
            return Ok(probe);
        }
        Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Clickhouse => {}
    }
    let tunnel = Tunnel::for_connection(cfg, ssh_secret).await?;
    match cfg.driver {
        Driver::Clickhouse => return Ok(open_clickhouse(cfg, password, tunnel, started).await?.1),
        Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Duckdb => {}
    }
    let (probe, _) = probe(cfg, password.as_deref(), tunnel.as_ref(), started).await?;
    Ok(probe)
}

/// DuckDB's file on its engine, which is what connecting to it is. With no time limit: a
/// file left by a crash has its last changes to take in first, however long that is, and
/// it couldn't be hurried.
async fn open_duckdb(cfg: &ConnectionConfig, started: Instant) -> Result<(Session, Probe), Failure> {
    let path = expand_home(&cfg.file.path);
    let session = Session::over(duckdb_driver::open(&path, !cfg.opens_read_only()).await?);
    let server = session.catalog().server_version().await?;
    let tables = session.catalog().tables().await?.iter().filter(|t| !t.table.is_view).count();
    let probe =
        Probe { server, detail: Some(tables_found(tables)), database: None, elapsed: started.elapsed() };
    Ok((session, probe))
}

/// Signs in to ClickHouse, which is all that connecting to it is: each question after it is a
/// request of its own. `tunnel` lasts as long as the session.
async fn open_clickhouse(
    cfg: &ConnectionConfig,
    password: Option<String>,
    tunnel: Option<Tunnel>,
    started: Instant,
) -> Result<(Session, Probe), Failure> {
    let driver = clickhouse_driver::open(cfg, password.unwrap_or_default(), tunnel, time_limit(cfg)).await?;
    let (server, database) = (driver.version(), Some(driver.database().to_owned()));
    let probe = Probe { server, detail: None, database, elapsed: started.elapsed() };
    Ok((Session::over(driver), probe))
}

fn tables_found(count: usize) -> String {
    if count == 1 { "1 table".into() } else { format!("{count} tables") }
}

/// The connection settings, pointed at the tunnel if there is one.
fn routed(cfg: &ConnectionConfig, tunnel: Option<&Tunnel>) -> ConnectionConfig {
    let mut route = cfg.clone();
    if let Some(tunnel) = tunnel {
        route.server.host = "127.0.0.1".to_owned();
        route.server.port = tunnel.port();
    }
    route
}

/// What the server says on a connection of its own, and the settings that got it, for the
/// connections opened after it.
async fn probe(
    cfg: &ConnectionConfig,
    pw: Option<&str>,
    tunnel: Option<&Tunnel>,
    started: Instant,
) -> Result<(Probe, ConnectionConfig), Failure> {
    let mut route = routed(cfg, tunnel);
    let (server, detail, database) = bounded(cfg, async {
        Ok(match cfg.driver {
            Driver::Postgres => {
                // Read-only as browsing's connections are (Session::read_only), and
                // checked first, unprepared, so a connection pooler in between, which
                // refuses the setting or drops it, is found here and not as a lost
                // connection once the window's open.
                let mut conn = PgConnection::connect_with(&pg_read_only(pg_options(&route, pw))).await?;
                let on: String =
                    sqlx::raw_sql("SHOW transaction_read_only").fetch_one(&mut conn).await?.try_get(0)?;
                if on != "on" {
                    let _ = conn.close().await;
                    return Err(sqlx::Error::Configuration(Box::new(PoolerDropped)));
                }
                let version = pg_version(&mut conn).await?;
                if let Some(old) = TooOld::is(&version) {
                    let _ = conn.close().await;
                    return Err(old.into());
                }
                let database: String =
                    sqlx::query_scalar("SELECT current_database()::text").fetch_one(&mut conn).await?;
                let _ = conn.close().await;
                (version, None, Some(database))
            }
            Driver::Mysql | Driver::Mariadb => {
                let (mut conn, tls) = mysql_sign_in::sign_in(&route, pw).await?;
                route.server.my_tls = tls;
                let version = mysql_version(&mut conn).await?;
                if let Some(old) = TooOld::mysql(&version) {
                    let _ = conn.close().await;
                    return Err(old.into());
                }
                let database: Option<String> =
                    sqlx::query_scalar("SELECT CAST(DATABASE() AS CHAR)").fetch_one(&mut conn).await?;
                let _ = conn.close().await;
                (mysql_server_name(&version), None, database)
            }
            Driver::Sqlite => {
                let mut conn = SqliteConnection::connect_with(&sqlite_options(cfg)).await?;
                let version = sqlite_version(&mut conn).await?;
                let tables = sqlite_tables(&mut conn).await?;
                let _ = conn.close().await;
                (version, Some(tables), None)
            }
            Driver::Duckdb => unreachable!("open_duckdb's"),
            Driver::Clickhouse => unreachable!("open_clickhouse's"),
        })
    })
    .await?;
    Ok((Probe { server, detail, database, elapsed: started.elapsed() }, route))
}

/// Opens a small pool for the workspace.
///
/// The handshake runs on a direct connection first: a pool retries failed
/// connects until its acquire timeout, which would turn an instant
/// "connection refused" into a slow, vague timeout. Once that succeeds the
/// pool itself connects lazily.
pub async fn open(cfg: &ConnectionConfig, password: Option<String>) -> Result<(Session, Probe), Failure> {
    open_with(cfg, password, None).await
}

/// [`open`], with the SSH password or key passphrase if it needs one.
pub async fn open_with(
    cfg: &ConnectionConfig,
    password: Option<String>,
    ssh_secret: Option<String>,
) -> Result<(Session, Probe), Failure> {
    preflight(cfg)?;
    let started = Instant::now();
    match cfg.driver {
        Driver::Duckdb => return open_duckdb(cfg, started).await,
        Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Clickhouse => {}
    }
    let tunnel = Tunnel::for_connection(cfg, ssh_secret).await?;
    match cfg.driver {
        Driver::Clickhouse => return open_clickhouse(cfg, password, tunnel, started).await,
        Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Duckdb => {}
    }
    let pw = password.as_deref();
    let (probe, route) = probe(cfg, pw, tunnel.as_ref(), started).await?;
    let limit = time_limit(cfg);
    // The pool's options hold the tunnel, so it lasts exactly as long as the pool.
    let kept = Arc::new(tunnel);
    let pools = match cfg.driver {
        Driver::Postgres => Pools::Postgres(
            PgPoolOptions::new()
                .max_connections(POOL_SIZE)
                .acquire_timeout(limit)
                .after_connect(move |_, _| {
                    let _kept = &kept;
                    Box::pin(async { Ok(()) })
                })
                .connect_lazy_with(pg_options(&route, pw)),
        ),
        Driver::Mysql | Driver::Mariadb => Pools::Mysql(
            MySqlPoolOptions::new()
                .max_connections(POOL_SIZE)
                .acquire_timeout(limit)
                .after_connect(move |_, _| {
                    let _kept = &kept;
                    Box::pin(async { Ok(()) })
                })
                .connect_lazy_with(mysql_options(&route, pw)),
            Flavor::of(&probe.server),
        ),
        Driver::Sqlite => {
            // Kept as the tunnel is.
            let open = duckdb_driver::sqlite_opens(&expand_home(&cfg.file.path));
            Pools::Sqlite(
                SqlitePoolOptions::new()
                    .max_connections(POOL_SIZE)
                    .acquire_timeout(limit)
                    .after_connect(move |_, _| {
                        let _open = &open;
                        Box::pin(async { Ok(()) })
                    })
                    .connect_lazy_with(sqlite_options(cfg)),
            )
        }
        Driver::Duckdb => unreachable!("open_duckdb's"),
        Driver::Clickhouse => unreachable!("open_clickhouse's"),
    };
    let its = can::Can::of(pools.dialect());
    let can = can::Can {
        float_casts: its.float_casts && casts_to_float(&probe.server),
        renames: its.renames && renames_by_name(cfg.driver, &probe.server),
        ..if cfg.opens_read_only() { its.read_only() } else { its }
    };
    Ok((Session::on(pools, can), probe))
}

/// Problems we can name before touching the network.
fn preflight(cfg: &ConnectionConfig) -> Result<(), Failure> {
    match cfg.driver {
        Driver::Sqlite => {
            let path = expand_home(&cfg.file.path);
            // SQLite would open it, find it isn't its own and close it, and the lock DuckDB
            // has on it would go with that (duckdb_driver::engine).
            if duckdb_driver::has(&path) {
                return Err(Failure::new(
                    format!("{} isn't a SQLite database", duckdb_driver::name(&path)),
                    "It's a DuckDB file: pick DuckDB at the top right.",
                ));
            }
            if !path.is_file() {
                return Err(no_file(cfg));
            }
        }
        Driver::Duckdb => {
            let path = expand_home(&cfg.file.path);
            if !path.is_file() {
                return Err(no_file(cfg));
            }
            // The same the other way round: SQLite's lock would go.
            if duckdb_driver::sqlite_has(&path) {
                return Err(duckdb_driver::is_sqlite(&path));
            }
        }
        Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Clickhouse => {
            let socket = cfg.server.host.starts_with('/');
            if socket && cfg.driver == Driver::Clickhouse {
                return Err(Failure::new(
                    "ClickHouse can't be reached through a Unix socket",
                    "Enter its host and its HTTP port: 8123, or 8443 with TLS.",
                ));
            }
            if cfg.ssh.enabled {
                if socket {
                    return Err(Failure::new(
                        "A Unix socket can't be reached over SSH",
                        "Enter the database's host and port as the SSH server sees them.",
                    ));
                }
                // Over SSH the database is reached at 127.0.0.1, which no certificate names.
                let names_checked = match cfg.driver {
                    Driver::Postgres => cfg.server.pg_ssl == PgSsl::VerifyFull,
                    Driver::Mysql | Driver::Mariadb => cfg.server.my_tls == MyTls::VerifyIdentity,
                    // Its driver asks for the server's own name all the same.
                    Driver::Clickhouse => false,
                    Driver::Sqlite | Driver::Duckdb => false,
                };
                if names_checked {
                    return Err(Failure::new(
                        "Checking the certificate's host name doesn't work over SSH",
                        "Choose the setting that checks the certificate only, one step less strict.",
                    ));
                }
            }
        }
    }
    Ok(())
}

fn no_file(cfg: &ConnectionConfig) -> Failure {
    Failure::new(
        format!("No {} file at {}", cfg.driver.label(), cfg.file.path),
        "Pick an existing database file with Browse.",
    )
}

fn time_limit(cfg: &ConnectionConfig) -> Duration {
    match cfg.driver {
        Driver::Sqlite | Driver::Duckdb => SQLITE_TIMEOUT,
        Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Clickhouse => {
            Duration::from_secs(cfg.server.timeout_secs.into())
        }
    }
}

async fn bounded<T>(
    cfg: &ConnectionConfig,
    work: impl Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, Failure> {
    let limit = time_limit(cfg);
    match tokio::time::timeout(limit, work).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(describe(&err, cfg)),
        Err(_) => Err(timed_out(&target(cfg), limit)),
    }
}

/// `options` asking that every transaction be read-only, from the moment it connects.
fn pg_read_only(options: PgConnectOptions) -> PgConnectOptions {
    options.options([("default_transaction_read_only", "on")])
}

fn pg_options(cfg: &ConnectionConfig, password: Option<&str>) -> PgConnectOptions {
    let s = &cfg.server;
    let mut opts = PgConnectOptions::new_without_pgpass()
        .port(s.port)
        .application_name(crate::APP_NAME)
        .ssl_mode(match s.pg_ssl {
            PgSsl::Disable => PgSslMode::Disable,
            PgSsl::Prefer => PgSslMode::Prefer,
            PgSsl::Require => PgSslMode::Require,
            PgSsl::VerifyCa => PgSslMode::VerifyCa,
            PgSsl::VerifyFull => PgSslMode::VerifyFull,
        });
    // A host starting with '/' is a Unix socket directory, as in libpq.
    opts = if s.host.starts_with('/') { opts.socket(&s.host) } else { opts.host(&s.host) };
    // What's typed, even nothing (the form asks for one, but a connection saved
    // before it did may have none): left unset, sqlx would sign in as $PGUSER or
    // the computer's login name, which the form doesn't show (decided 2026-12-18).
    opts = opts.username(&s.user);
    if let Some(pw) = password.filter(|p| !p.is_empty()) {
        opts = opts.password(pw);
    }
    if !s.database.is_empty() {
        opts = opts.database(&s.database);
    }
    opts
}

fn mysql_options(cfg: &ConnectionConfig, password: Option<&str>) -> MySqlConnectOptions {
    let s = &cfg.server;
    let mut opts = MySqlConnectOptions::new().port(s.port).ssl_mode(match s.my_tls {
        MyTls::Disabled => MySqlSslMode::Disabled,
        MyTls::Preferred => MySqlSslMode::Preferred,
        MyTls::Required => MySqlSslMode::Required,
        MyTls::VerifyCa => MySqlSslMode::VerifyCa,
        MyTls::VerifyIdentity => MySqlSslMode::VerifyIdentity,
    });
    opts = opts.enable_cleartext_plugin(mysql_sign_in::may_send_password(s.my_tls));
    opts = if s.host.starts_with('/') { opts.socket(&s.host) } else { opts.host(&s.host) };
    if !s.user.is_empty() {
        opts = opts.username(&s.user);
    }
    if let Some(pw) = password.filter(|p| !p.is_empty()) {
        opts = opts.password(pw);
    }
    if !s.database.is_empty() {
        opts = opts.database(&s.database);
    }
    opts
}

fn sqlite_options(cfg: &ConnectionConfig) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(expand_home(&cfg.file.path))
        .read_only(cfg.opens_read_only())
        .foreign_keys(cfg.file.foreign_keys)
        .create_if_missing(false)
}

async fn pg_version<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Postgres>,
) -> Result<String, sqlx::Error> {
    let raw: String = sqlx::query_scalar("SHOW server_version").fetch_one(executor).await?;
    // "16.4 (Homebrew)" -> "16.4"
    let version = raw.split_whitespace().next().unwrap_or(&raw);
    Ok(format!("PostgreSQL {version}"))
}

/// "8.0.36-0ubuntu0.22.04.1", for [`mysql_server_name`] to name.
async fn mysql_version<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::MySql>,
) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT VERSION()").fetch_one(executor).await
}

/// "8.0.36-0ubuntu0.22.04.1" -> "MySQL 8.0.36"; "11.4.2-MariaDB-ubu2404" -> "MariaDB 11.4.2",
/// and so is "5.5.5-11.4.2-MariaDB", as it greets a client: old replicas read a 1 in front.
fn mysql_server_name(raw: &str) -> String {
    let raw = raw.strip_prefix("5.5.5-").filter(|_| raw.contains("MariaDB")).unwrap_or(raw);
    let version = raw.split('-').next().unwrap_or(raw);
    if raw.contains("MariaDB") { format!("MariaDB {version}") } else { format!("MySQL {version}") }
}

/// Whether a MySQL or MariaDB server, named as [`mysql_server_name`] does, takes
/// `CAST(19.99 AS FLOAT)`. A version that can't be read doesn't.
fn casts_to_float(server: &str) -> bool {
    since(server, [8, 0, 17], [10, 4, 5])
}

/// Whether a server takes RENAME COLUMN and RENAME INDEX, which only MySQL and MariaDB came to
/// late. A version that can't be read is given what every one of theirs takes.
fn renames_by_name(driver: Driver, server: &str) -> bool {
    match driver {
        Driver::Mysql | Driver::Mariadb => since(server, [8, 0, 0], [10, 5, 2]),
        Driver::Postgres | Driver::Sqlite | Driver::Duckdb | Driver::Clickhouse => true,
    }
}

/// Whether a server named as [`mysql_server_name`] does is of that version of its own, or later.
fn since(server: &str, mysql: [u32; 3], mariadb: [u32; 3]) -> bool {
    let since = match Flavor::of(server) {
        Flavor::Mysql => mysql,
        Flavor::Mariadb => mariadb,
    };
    let version = server.rsplit(' ').next().unwrap_or_default();
    let mut parts = version.split('.').map(|part| part.parse().unwrap_or(0));
    let version: [u32; 3] = std::array::from_fn(|_| parts.next().unwrap_or(0));
    version >= since
}

async fn sqlite_version<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
) -> Result<String, sqlx::Error> {
    let version: String = sqlx::query_scalar("SELECT sqlite_version()").fetch_one(executor).await?;
    Ok(format!("SQLite {version}"))
}

async fn sqlite_tables<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
) -> Result<String, sqlx::Error> {
    let count: u32 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
    )
    .fetch_one(executor)
    .await?;
    Ok(tables_found(count as usize))
}

fn target(cfg: &ConnectionConfig) -> String {
    match cfg.driver {
        Driver::Sqlite | Driver::Duckdb => cfg.file.path.clone(),
        Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Clickhouse => {
            format!("{}:{}", cfg.server.host, cfg.server.port)
        }
    }
}

fn timed_out(where_: &str, limit: Duration) -> Failure {
    Failure::new(
        format!("No response from {where_} after {} s", limit.as_secs()),
        "Check the host and port, and that no firewall or VPN is in the way.",
    )
}

/// Turns a driver error into a sentence naming the likely cause.
fn describe(err: &sqlx::Error, cfg: &ConnectionConfig) -> Failure {
    if pooler_refused(err) {
        return Failure::pooler();
    }
    if let Some(old) = TooOld::said_by(err) {
        return old;
    }
    if let Some(refused) = mysql_sign_in::refused(err, cfg.server.my_tls) {
        return refused;
    }
    let where_ = target(cfg);
    match err {
        sqlx::Error::Io(io) => describe_io(io, &where_, &cfg.server.host, time_limit(cfg)),
        sqlx::Error::Tls(e) => Failure::new(
            format!("TLS handshake with {where_} failed: {e}"),
            "The server may not offer TLS, or its certificate doesn't match the host. Try a less strict SSL mode.",
        ),
        sqlx::Error::PoolTimedOut => timed_out(&where_, time_limit(cfg)),
        sqlx::Error::Database(db) => {
            let message = db.message().to_owned();
            let mysql_number = db.try_downcast_ref::<MySqlDatabaseError>().map(|e| e.number());
            match (db.code().as_deref(), mysql_number) {
                // invalid_password / invalid_authorization_specification; ER_ACCESS_DENIED_ERROR
                (Some("28P01" | "28000"), _) | (_, Some(1045)) => {
                    Failure::new(message, "Check the user name and password.")
                }
                // invalid_catalog_name; ER_BAD_DB_ERROR
                (Some("3D000"), _) | (_, Some(1049)) => Failure::new(
                    message,
                    "Check the database name, or leave it empty to use the server's default.",
                ),
                // SQLITE_NOTADB
                (Some("26"), _) if cfg.driver == Driver::Sqlite => {
                    let path = expand_home(&cfg.file.path);
                    if duckdb_driver::is_one(&path) {
                        return Failure::new(
                            format!("{} isn't a SQLite database", duckdb_driver::name(&path)),
                            "It's a DuckDB file: pick DuckDB at the top right.",
                        );
                    }
                    Failure::new(message, "This file doesn't look like a SQLite database.")
                }
                _ => Failure::plain(message),
            }
        }
        other => Failure::plain(other.to_string()),
    }
}

/// Why there's no getting to `where_`, on `host`, in the `limit` it was given.
fn describe_io(io: &io::Error, where_: &str, host: &str, limit: Duration) -> Failure {
    match io.kind() {
        io::ErrorKind::ConnectionRefused => Failure::new(
            format!("Connection refused by {where_}"),
            "Nothing is listening there. Is the server running, and is the port right?",
        ),
        io::ErrorKind::TimedOut => timed_out(where_, limit),
        _ => {
            let text = io.to_string();
            let unresolved =
                ["lookup address", "nodename nor servname", "Name or service not known", "No such host"]
                    .iter()
                    .any(|needle| text.contains(needle));
            if unresolved {
                Failure::new(
                    format!("Couldn't resolve host “{host}”"),
                    "Check the spelling, or connect to the VPN the host lives behind.",
                )
            } else {
                Failure::plain(format!("Couldn't reach {where_}: {text}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Draft;

    fn sqlite_cfg(path: &std::path::Path) -> ConnectionConfig {
        file_cfg(Driver::Sqlite, path)
    }

    fn file_cfg(driver: Driver, path: &std::path::Path) -> ConnectionConfig {
        let mut d = Draft::new();
        d.set_driver(driver);
        d.path = path.display().to_string();
        d.to_config(false).unwrap()
    }

    /// A test server named as `user:password@host:port/database`, as the
    /// `OTTOSQL_TEST_*` variables do.
    fn server_from_spec(spec: &str, driver: Driver) -> (ConnectionConfig, String) {
        let (credentials, address) = spec.rsplit_once('@').expect("user:password@host:port");
        let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
        let (host_port, database) = address.split_once('/').unwrap_or((address, ""));
        let (host, port) = host_port.rsplit_once(':').expect("host:port");
        let mut d = Draft::new();
        d.set_driver(driver);
        d.host = host.into();
        d.port = port.into();
        d.user = user.into();
        d.database = database.into();
        (d.to_config(false).unwrap(), password.to_owned())
    }

    /// Runs `sql` straight on a session's pool, below anything of the app's that
    /// checks or refuses it: for testing a server's own guard.
    async fn straight(session: &Session, sql: &str) -> Result<(), sqlx::Error> {
        let sql = sqlx::AssertSqlSafe(sql.to_owned());
        match session.driver().test_pool().unwrap() {
            TestPool::Postgres(pool) => sqlx::raw_sql(sql).execute(pool).await.map(drop),
            TestPool::Mysql(pool) => sqlx::raw_sql(sql).execute(pool).await.map(drop),
            TestPool::Sqlite(pool) => sqlx::raw_sql(sql).execute(pool).await.map(drop),
        }
    }

    /// The read-only side refuses a console and every write before anything
    /// reaches the database, so no script given to it can switch its connection
    /// back to read-write (AI-11). Once it could: the shared suite found a script on
    /// a console there that wrote, on PostgreSQL, MySQL and MariaDB (23 Dec 2026).
    #[tokio::test]
    async fn a_read_only_session_refuses_a_console_and_every_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refuses.sqlite3");
        crate::sample::create_sqlite(&path, 25).await.unwrap();
        let (session, _) = open(&sqlite_cfg(&path), None).await.unwrap();
        let reader = session.read_only();
        let side = reader.as_session();
        let says = |message: &str| message.contains("only reads");

        let console = side.console().await;
        assert!(console.as_ref().is_err_and(|f| says(&f.message)), "a console opened");
        let delete = write::Statement {
            sql: "DELETE FROM customers".into(),
            params: vec![],
            preview: "DELETE FROM customers".into(),
            together: None,
        };
        let applied = write::apply(side, &[delete]).await;
        assert!(applied.as_ref().is_err_and(|f| says(&f.message)), "{applied:?}");
        let drop_it = write::SchemaRun::of(vec!["DROP TABLE customers".into()]);
        let committed = write::commit(side, &[], &[drop_it]).await;
        assert!(committed.as_ref().is_err_and(|f| says(&f.failure.message)), "a commit ran");
        let load = import::Load {
            table: browse::TableRef { schema: None, name: "customers".into(), is_view: false },
            create: None,
            columns: vec!["id".into()],
            key: vec![],
            conflict: import::Conflict::Stop,
            rows: vec![(1, vec![Some("1000".into())])],
        };
        let stop = std::sync::atomic::AtomicBool::new(false);
        let imported = import::write(side, &load, &stop, |_| {}).await;
        assert!(imported.as_ref().is_err_and(|r| says(&r.message)), "{imported:?}");
        assert!(side.test_pool().is_none(), "its pool is out of reach");
        reader.close().await;

        // The session itself carries on as it was.
        let mut console = session.console().await.unwrap();
        let rows = query::run(&mut console, "SELECT count(*) FROM customers", None).await.unwrap();
        assert_eq!(rows.rows[0][0].as_deref(), Some("25"));
        console.discard();
        session.close().await;
    }

    /// A commit of one edit, an import of one row and a commit of one schema
    /// change on `table` (`id`, `name`, rows 1 to 3), straight on `driver`, with
    /// no session check in front. Each lands on a driver that can write.
    async fn three_writes(driver: &dyn driver::Driver, table: &str) -> [Result<(), String>; 3] {
        let delete = format!("DELETE FROM {table} WHERE id = 1");
        let edit = write::Statement::alone(delete.clone(), vec![], delete);
        let edited = driver.commit(&[edit], &[], &write::Watch::default()).await;
        let load = import::Load {
            table: browse::TableRef { schema: None, name: table.into(), is_view: false },
            create: None,
            columns: vec!["id".into(), "name".into()],
            key: vec![],
            conflict: import::Conflict::Stop,
            rows: vec![(1, vec![Some("4".into()), Some("d".into())])],
        };
        let stop = std::sync::atomic::AtomicBool::new(false);
        let imported = driver.import(&load, &stop, &|_| {}).await;
        let drop_it = write::SchemaRun::of(vec![format!("DROP TABLE {table}")]);
        let dropped = driver.commit(&[], &[drop_it], &write::Watch::default()).await;
        [
            edited.map_err(|f| f.failure.message),
            imported.map(drop).map_err(|r| r.message),
            dropped.map_err(|f| f.failure.message),
        ]
    }

    /// The read-only side's driver refuses every write by itself: what a driver
    /// gives for `read_only` has to hold with no session check in front (AI-11),
    /// as each driver after sqlx's will have to. The same writes land on the
    /// session's own driver, so each is one that would. The servers' are below.
    #[tokio::test]
    async fn a_read_only_driver_refuses_every_write_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("driver.sqlite3");
        crate::sample::create_sqlite(&path, 25).await.unwrap();
        let (session, _) = open(&sqlite_cfg(&path), None).await.unwrap();
        let mut console = session.console().await.unwrap();
        for sql in [
            "CREATE TABLE guard (id integer PRIMARY KEY, name text NOT NULL)",
            "INSERT INTO guard VALUES (1, 'a'), (2, 'b'), (3, 'c')",
        ] {
            query::run(&mut console, sql, None).await.unwrap();
        }
        let reader = session.read_only();
        let refused = three_writes(reader.as_session().driver(), "guard").await;
        assert!(refused.iter().all(Result::is_err), "{refused:?}");
        reader.close().await;
        let sql = "SELECT count(*), min(id), max(id) FROM guard";
        let rows = query::run(&mut console, sql, None).await.unwrap();
        let found: Vec<_> = rows.rows[0].iter().map(Option::as_deref).collect();
        assert_eq!(found, [Some("3"), Some("1"), Some("3")]);
        console.discard();

        let landed = three_writes(session.driver(), "guard").await;
        assert!(landed.iter().all(Result::is_ok), "{landed:?}");
        session.close().await;
    }

    /// The same on a DuckDB file open for changes, whose two sides are one engine: what
    /// keeps the reading one from writing is the transaction it's in.
    #[tokio::test]
    async fn a_read_only_duckdb_driver_refuses_every_write_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("driver.duckdb");
        let make = "CREATE TABLE guard (id INTEGER PRIMARY KEY, name VARCHAR NOT NULL);
            INSERT INTO guard VALUES (1, 'a'), (2, 'b'), (3, 'c')";
        duckdb::Connection::open(&path).unwrap().execute_batch(make).unwrap();
        let mut config = file_cfg(Driver::Duckdb, &path);
        config.file.allow_changes = true;
        let (session, _) = open(&config, None).await.unwrap();
        let mut console = session.console().await.unwrap();
        let reader = session.read_only();
        assert!(session.can().change && !reader.as_session().can().change);
        let [edit, import, schema] = three_writes(reader.as_session().driver(), "guard").await;
        for refused in [edit, import, schema] {
            assert!(refused.as_ref().is_err_and(|why| why.contains("read-only")), "{refused:?}");
        }
        // What's asked of that side in words of its own is refused the same.
        for sql in ["DELETE FROM guard", "DROP TABLE guard", "CREATE TABLE more (i INTEGER)"] {
            let refused = reader.as_session().driver().lookup(sql.into()).await.unwrap_err();
            assert!(refused.message.contains("read-only"), "{sql}: {refused:?}");
        }
        assert!(reader.as_session().console().await.is_err(), "no query tab of its own");
        reader.close().await;
        let sql = "SELECT count(*), min(id), max(id) FROM guard";
        let kept = query::run(&mut console, sql, None).await.unwrap().rows;
        let kept: Vec<String> = kept[0].iter().flatten().map(|v| v.to_string()).collect();
        assert_eq!(kept, ["3", "1", "3"]);

        let [edit, import, schema] = three_writes(session.driver(), "guard").await;
        assert_eq!((edit, import, schema), (Ok(()), Ok(()), Ok(())));
        let sql = "SELECT count(*) FROM duckdb_tables()";
        let left = query::run(&mut console, sql, None).await.unwrap().rows;
        assert_eq!(left[0][0].as_ref().map(|v| v.to_string()).as_deref(), Some("0"), "the table went");
        console.discard();
        session.close().await;
    }

    /// A file opened read-only says so before SQLite is asked, for a commit, a
    /// schema change and an import; its reason is each table's too, a view's
    /// included; and SQL typed in a query tab is SQLite's to refuse (CONN-16).
    #[tokio::test]
    async fn a_connection_opened_read_only_refuses_changes_in_its_own_words() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("opened.sqlite3");
        crate::sample::create_sqlite(&path, 25).await.unwrap();
        let duck = dir.path().join("opened.duckdb");
        let make = "CREATE TABLE plans(id INTEGER PRIMARY KEY); INSERT INTO plans VALUES (1), (2)";
        duckdb::Connection::open(&duck).unwrap().execute_batch(make).unwrap();
        for (driver, path, words) in
            [(Driver::Sqlite, &path, "readonly database"), (Driver::Duckdb, &duck, "open read-only")]
        {
            let before = std::fs::read(path).unwrap();
            let mut config = file_cfg(driver, path);
            // DuckDB's is from the start.
            config.file.read_only = driver == Driver::Sqlite;
            assert!(config.opens_read_only());
            let (session, _) = open(&config, None).await.unwrap();
            assert!(!session.can().change);
            for (what, refused) in ["an edit", "an import", "a schema change"].into_iter().zip({
                let delete = "DELETE FROM plans WHERE id = 1".to_owned();
                let edit = write::Statement::alone(delete.clone(), vec![], delete);
                let edited = write::apply(&session, &[edit]).await.map_err(|f| f.message);
                let load = import::Load {
                    table: browse::TableRef { schema: None, name: "plans".into(), is_view: false },
                    create: None,
                    columns: vec!["id".into()],
                    key: vec![],
                    conflict: import::Conflict::Stop,
                    rows: vec![(1, vec![Some("99".into())])],
                };
                let stop = std::sync::atomic::AtomicBool::new(false);
                let imported = import::write(&session, &load, &stop, |_| {}).await;
                let run = write::SchemaRun::of(vec!["DROP TABLE plans".into()]);
                let dropped = write::commit(&session, &[], &[run]).await;
                [edited, imported.map(drop).map_err(|r| r.message), dropped.map_err(|f| f.failure.message)]
            }) {
                assert_eq!(refused, Err(READ_ONLY.to_owned()), "{driver:?}: {what}");
            }
            for table in browse::tables(&session).await.unwrap() {
                let shape = browse::shape(&session, &table.table, None).await.unwrap();
                assert_eq!(shape.read_only.as_deref(), Some(READ_ONLY), "{}", table.label);
            }
            let mut console = session.console().await.unwrap();
            let refused = query::run(&mut console, "DELETE FROM plans", None).await.unwrap_err();
            assert!(refused.failure.message.contains(words), "{refused:?}");
            console.discard();
            session.close().await;
            assert!(std::fs::read(path).unwrap() == before, "{driver:?}");
        }

        let mut config = sqlite_cfg(&path);
        // The box says nothing about a server, which may still carry it.
        config.driver = Driver::Postgres;
        assert!(!config.opens_read_only());
        // Opened without it, a connection can; the side that only reads never can.
        let (session, _) = open(&sqlite_cfg(&path), None).await.unwrap();
        let reader = session.read_only();
        assert!(session.can().change && !reader.as_session().can().change);
        reader.close().await;
        session.close().await;
    }

    /// The servers' own guard on the read-only side's connections, with nothing
    /// checking a statement first: each write is refused there. Before that, the
    /// side refuses a console, and its driver a commit and an import, as they do
    /// on SQLite. Moved here from tests/live_servers.rs on 23 Dec 2026, when those
    /// connections went out of reach of code outside this module. SQLite's own
    /// guard is the test below. Each server runs when its variable names a test
    /// server and `OTTOSQL_TEST_WRITE=1`.
    #[tokio::test]
    async fn a_read_only_server_connection_refuses_every_write() {
        if std::env::var("OTTOSQL_TEST_WRITE").as_deref() != Ok("1") {
            return;
        }
        let servers = [
            ("OTTOSQL_TEST_PG_WRITE", Driver::Postgres),
            ("OTTOSQL_TEST_MYSQL", Driver::Mysql),
            ("OTTOSQL_TEST_MARIADB", Driver::Mariadb),
        ];
        for (var, driver) in servers {
            let Ok(spec) = std::env::var(var) else { continue };
            let (config, password) = server_from_spec(&spec, driver);
            let (session, _) = open(&config, Some(password)).await.unwrap_or_else(|f| panic!("{var}: {f:?}"));
            let run = |session: &Session, sql: &str| {
                let (session, sql) = (session.clone(), sql.to_owned());
                async move {
                    let mut console = session.console().await.unwrap();
                    let outcome = query::run(&mut console, &sql, Some(10)).await;
                    console.discard();
                    outcome
                }
            };
            let count = || async {
                let found = run(&session, "SELECT count(*) FROM ottosql_ro_guard").await.unwrap();
                found.rows[0][0].as_deref().map(str::to_owned)
            };
            // A function of the database's own that writes when it's called.
            let (unwipe, wipe) = match driver {
                Driver::Postgres => (
                    "DROP FUNCTION IF EXISTS ottosql_ro_guard_wipe()",
                    "CREATE FUNCTION ottosql_ro_guard_wipe() RETURNS int LANGUAGE plpgsql AS \
                     $$ BEGIN DELETE FROM ottosql_ro_guard; RETURN 1; END $$",
                ),
                Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Duckdb | Driver::Clickhouse => (
                    "DROP FUNCTION IF EXISTS ottosql_ro_guard_wipe",
                    "CREATE FUNCTION ottosql_ro_guard_wipe() RETURNS int DETERMINISTIC MODIFIES SQL DATA \
                     BEGIN DELETE FROM ottosql_ro_guard; RETURN 1; END",
                ),
            };
            for sql in [
                unwipe,
                "DROP TABLE IF EXISTS ottosql_ro_guard",
                "DROP TABLE IF EXISTS ottosql_ro_guard_more",
                "CREATE TABLE ottosql_ro_guard (id int PRIMARY KEY, name varchar(32) NOT NULL)",
                "INSERT INTO ottosql_ro_guard VALUES (1, 'a'), (2, 'b'), (3, 'c')",
                wipe,
            ] {
                run(&session, sql).await.unwrap_or_else(|e| panic!("{var}: {sql}: {e:?}"));
            }
            let reader = session.read_only();
            let console = reader.as_session().console().await;
            let only_reads = console.is_err_and(|f| f.message.contains("only reads"));
            assert!(only_reads, "{var}: a console opened on the read-only side");
            let found = straight(reader.as_session(), "SELECT count(*) FROM ottosql_ro_guard").await;
            assert!(found.is_ok(), "{var}: it reads: {found:?}");
            for write in [
                "INSERT INTO ottosql_ro_guard VALUES (4, 'd')",
                "UPDATE ottosql_ro_guard SET name = 'x'",
                "DELETE FROM ottosql_ro_guard",
                "TRUNCATE TABLE ottosql_ro_guard",
                "DROP TABLE ottosql_ro_guard",
                "CREATE TABLE ottosql_ro_guard_more (a int)",
                "SELECT ottosql_ro_guard_wipe()",
            ] {
                let result = straight(reader.as_session(), write).await;
                assert!(result.is_err(), "{var}: {write}: {result:?}");
            }
            let refused = three_writes(reader.as_session().driver(), "ottosql_ro_guard").await;
            assert!(refused.iter().all(Result::is_err), "{var}: {refused:?}");
            assert_eq!(count().await.as_deref(), Some("3"), "{var}");
            let ends = run(&session, "SELECT min(id), max(id) FROM ottosql_ro_guard").await.unwrap();
            let found: Vec<_> = ends.rows[0].iter().map(Option::as_deref).collect();
            assert_eq!(found, [Some("1"), Some("3")], "{var}");
            reader.close().await;
            // The session's own connections can still write: read-only doesn't spread.
            run(&session, "DELETE FROM ottosql_ro_guard WHERE id = 3").await.unwrap();
            assert_eq!(count().await.as_deref(), Some("2"), "{var}");
            run(&session, unwipe).await.unwrap();
            run(&session, "DROP TABLE ottosql_ro_guard").await.unwrap();
            session.close().await;
        }
    }

    /// Everything the catalog says about the tables and routines named `own…`,
    /// each with what was asked, to compare one side's answers with another's.
    async fn catalog_reads(session: &Session, own: &str) -> Vec<(String, String)> {
        let catalog = session.catalog();
        let mut said = vec![("server".to_owned(), catalog.server_version().await.unwrap())];
        said.push(("databases".to_owned(), format!("{:?}", catalog.databases().await.unwrap())));
        let listed = catalog.tables().await.unwrap().into_iter().map(|t| t.table);
        let tables: Vec<_> = listed.filter(|t| t.name.starts_with(own)).collect();
        for table in &tables {
            let columns = catalog.columns_and_key(table).await.unwrap();
            said.push((format!("columns of {}", table.name), format!("{columns:?}")));
            let structure = catalog.structure(table).await.unwrap();
            said.push((format!("structure of {}", table.name), format!("{structure:?}")));
        }
        let cards: std::collections::BTreeMap<_, _> =
            catalog.card_columns(&tables).await.unwrap().into_iter().collect();
        said.push(("cards".to_owned(), format!("{cards:?}")));
        for object in catalog.routines().await.unwrap().iter().filter(|o| o.name.starts_with(own)) {
            let read = match object.kind {
                routines::Kind::Sequence => format!("{:?}", catalog.sequence(object).await.unwrap()),
                routines::Kind::Function | routines::Kind::Procedure => {
                    format!("{:?}", catalog.routine(object).await.unwrap())
                }
            };
            said.push((format!("routine {}", object.name), read));
        }
        // Other tests' tables come and go on a shared server, so these two only have to answer.
        catalog.schema_details().await.unwrap();
        assert!(!catalog.schema_mark().await.unwrap().is_empty());
        said
    }

    /// Every catalog read answers on the read-only side, where the AI's lookups
    /// run, just as it does on the session: whatever a driver's catalog runs has
    /// to be allowed there. SQLite always; each server when its variable names a
    /// test server and `OTTOSQL_TEST_WRITE=1`.
    #[tokio::test]
    async fn the_catalog_says_the_same_on_the_read_only_side() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("catalog.sqlite3");
        crate::sample::create_sqlite(&path, 25).await.unwrap();
        let duck = dir.path().join("catalog.duckdb");
        drop(duckdb::Connection::open(&duck).unwrap());
        let mut to_fill = file_cfg(Driver::Duckdb, &duck);
        to_fill.file.allow_changes = true;
        let mut sides = vec![
            ("SQLite", Driver::Sqlite, open(&sqlite_cfg(&path), None).await.unwrap().0),
            ("DuckDB", Driver::Duckdb, open(&to_fill, None).await.unwrap().0),
        ];
        if std::env::var("OTTOSQL_TEST_WRITE").as_deref() == Ok("1") {
            for (var, driver) in [
                ("OTTOSQL_TEST_PG_WRITE", Driver::Postgres),
                ("OTTOSQL_TEST_MYSQL", Driver::Mysql),
                ("OTTOSQL_TEST_MARIADB", Driver::Mariadb),
            ] {
                let Ok(spec) = std::env::var(var) else { continue };
                let (config, password) = server_from_spec(&spec, driver);
                sides.push((var, driver, open(&config, Some(password)).await.unwrap().0));
            }
        }
        for (name, driver, session) in sides {
            let function = "CREATE FUNCTION ottosql_cat_twice(n int) RETURNS int";
            let (drop_function, routines) = match driver {
                Driver::Sqlite => (None, vec![]),
                Driver::Duckdb => (
                    Some("DROP FUNCTION IF EXISTS ottosql_cat_twice"),
                    vec![
                        "CREATE FUNCTION ottosql_cat_twice(n) AS n * 2".to_owned(),
                        "CREATE SEQUENCE ottosql_cat_seq START 7".to_owned(),
                    ],
                ),
                Driver::Postgres => (
                    Some("DROP FUNCTION IF EXISTS ottosql_cat_twice(int)"),
                    vec![
                        format!("{function} LANGUAGE sql AS $$ SELECT n * 2 $$"),
                        "CREATE SEQUENCE ottosql_cat_seq START 7".to_owned(),
                    ],
                ),
                Driver::Mysql => (
                    Some("DROP FUNCTION IF EXISTS ottosql_cat_twice"),
                    vec![format!("{function} DETERMINISTIC RETURN n * 2")],
                ),
                Driver::Clickhouse => unreachable!("its driver's tests"),
                Driver::Mariadb => (
                    Some("DROP FUNCTION IF EXISTS ottosql_cat_twice"),
                    vec![
                        format!("{function} DETERMINISTIC RETURN n * 2"),
                        "CREATE SEQUENCE ottosql_cat_seq START WITH 7 NOCACHE".to_owned(),
                    ],
                ),
            };
            let expected = routines.len();
            let mut away =
                vec!["DROP TABLE IF EXISTS ottosql_cat_child", "DROP TABLE IF EXISTS ottosql_cat_parent"];
            away.extend(drop_function);
            if expected == 2 {
                away.push("DROP SEQUENCE IF EXISTS ottosql_cat_seq");
            }
            let mut console = session.console().await.unwrap();
            let make = [
                "CREATE TABLE ottosql_cat_parent (id int PRIMARY KEY, name varchar(32) NOT NULL)".to_owned(),
                "CREATE TABLE ottosql_cat_child (id int PRIMARY KEY, parent int, \
                 CONSTRAINT ottosql_cat_fk FOREIGN KEY (parent) REFERENCES ottosql_cat_parent (id))"
                    .to_owned(),
                "CREATE INDEX ottosql_cat_by_name ON ottosql_cat_parent (name)".to_owned(),
            ];
            for sql in away.iter().map(|s| (*s).to_owned()).chain(make).chain(routines) {
                query::run(&mut console, &sql, None).await.unwrap_or_else(|e| panic!("{name}: {sql}: {e:?}"));
            }

            let reader = session.read_only();
            let there = catalog_reads(reader.as_session(), "ottosql_cat_").await;
            let here = catalog_reads(&session, "ottosql_cat_").await;
            assert_eq!(there, here, "{name}");
            // And they aren't alike by being empty: both tables, the key, the index, the routines.
            let of = |what: &str| here.iter().filter(|(asked, _)| asked.starts_with(what)).count();
            assert_eq!((of("structure"), of("routine")), (2, expected), "{name}: {here:?}");
            // DuckDB forgets what a key was called.
            let forgets = driver == Driver::Duckdb;
            for made in ["ottosql_cat_fk", "ottosql_cat_by_name"].into_iter().skip(forgets.into()) {
                let told =
                    here.iter().any(|(asked, said)| asked.starts_with("structure") && said.contains(made));
                assert!(told, "{name}: {made}");
            }
            reader.close().await;
            for sql in away {
                query::run(&mut console, sql, None).await.unwrap();
            }
            console.discard();
            session.close().await;
        }
    }

    /// A file has no server to reach, so SSH settings left from when its
    /// connection was a server's open no tunnel.
    #[tokio::test]
    async fn a_file_never_goes_through_a_tunnel() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no-tunnel.sqlite3");
        crate::sample::create_sqlite(&path, 25).await.unwrap();
        let mut config = sqlite_cfg(&path);
        config.ssh.enabled = true;
        config.ssh.host = "127.0.0.1".into();
        config.ssh.port = 1;
        assert!(Tunnel::for_connection(&config, None).await.unwrap().is_none());
        open(&config, None).await.unwrap().0.close().await;
    }

    /// A pooler that dropped the read-only setting is said as a pooler, never as
    /// a lost connection to try again; a timeout still is one.
    #[test]
    fn a_dropped_read_only_setting_is_a_pooler_not_a_lost_connection() {
        let dropped = sqlx::Error::Configuration(Box::new(PoolerDropped));
        assert!(pooler_refused(&dropped));
        assert!(!connection_failed(&dropped));
        let said = Failure::of(&dropped);
        assert_eq!((said.message.as_str(), said.broken), (POOLER, false));
        assert_eq!(describe(&dropped, &sqlite_cfg(std::path::Path::new("/x.db"))), said);
        assert!(!pooler_refused(&sqlx::Error::PoolTimedOut));
        assert!(Failure::of(&sqlx::Error::PoolTimedOut).broken);
        assert!(!pooler_refused(&confirmed(false).unwrap_err()));
    }

    /// Refused by SQLite itself, whatever's asked and in whichever journal mode.
    #[tokio::test]
    async fn a_read_only_session_can_t_change_the_file() {
        for journal in ["DELETE", "WAL"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("read-only.sqlite3");
            crate::sample::create_sqlite(&path, 25).await.unwrap();
            let opts = SqliteConnectOptions::new().filename(&path);
            let mut conn = SqliteConnection::connect_with(&opts).await.unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!("PRAGMA journal_mode = {journal}")))
                .execute(&mut conn)
                .await
                .unwrap();
            conn.close().await.unwrap();

            let (session, _) = open(&sqlite_cfg(&path), None).await.unwrap();
            let reader = session.read_only();
            let Some(TestPool::Sqlite(pool)) = reader.as_session().driver().test_pool() else {
                unreachable!()
            };
            let count = "SELECT count(*) FROM customers";
            let rows: i64 = sqlx::query_scalar(count).fetch_one(pool).await.unwrap();
            assert_eq!(rows, 25, "{journal}");
            let before = std::fs::read(&path).unwrap();

            for write in [
                "INSERT INTO customers (id) VALUES (1000)",
                "UPDATE customers SET name = 'x'",
                "DELETE FROM customers",
                "DROP TABLE customers",
                "CREATE TABLE more (a)",
            ] {
                assert!(sqlx::raw_sql(write).execute(pool).await.is_err(), "{journal}: {write}");
            }
            // Asking it to stop being read-only doesn't help: the file's open that way.
            let mut conn = pool.acquire().await.unwrap();
            sqlx::raw_sql("PRAGMA query_only = OFF").execute(&mut *conn).await.unwrap();
            assert!(sqlx::raw_sql("DELETE FROM customers").execute(&mut *conn).await.is_err(), "{journal}");
            drop(conn);

            reader.close().await;
            assert_eq!(std::fs::read(&path).unwrap(), before, "{journal}");

            // The window's own connections are as they were.
            let Some(TestPool::Sqlite(pool)) = session.driver().test_pool() else { unreachable!() };
            sqlx::raw_sql("DELETE FROM customers WHERE id = 1").execute(pool).await.unwrap();
            let rows: i64 = sqlx::query_scalar(count).fetch_one(pool).await.unwrap();
            assert_eq!(rows, 24, "{journal}");
            session.close().await;
        }
    }

    /// Numbers with a fraction, of four bytes and of eight: some a person would have, some at
    /// the ends of what a column takes, and some of every size, the same ones each time.
    fn numbers() -> Vec<(f32, f64)> {
        let mut numbers = vec![
            (19.99, 19.99),
            (0.1, 0.1 + 0.2),
            (0.3, 0.3),
            (-0.1, -0.1),
            (12.5, 12.5),
            (0.0, 0.0),
            (100.0, 5.0),
            // The first two show as 1234570, and only one of them is picked.
            (1234567.8, 1234567.8901234567),
            (1234568.5, 1234567.890123457),
            (1234568.5, 12345678901234567.0),
            (16777216.0, 9007199254740991.0),
            (f32::MAX, 1e22),
            (f32::MIN, 1.2345678901234568e16),
            (f32::MIN_POSITIVE, 1e-30),
            // The least there is, and one no cast of a few digits gives.
            (f32::from_bits(1), 2.0 / 3.0),
            (f32::from_bits(0x15ae_43fd), 1e15),
        ];
        let mut bits: u64 = 0x9E37_79B9_7F4A_7C15;
        while numbers.len() < 60 {
            bits ^= bits << 13;
            bits ^= bits >> 7;
            bits ^= bits << 17;
            let (four, eight) = (f32::from_bits(bits as u32), f64::from_bits(bits));
            // SQLite reads some past these as the number next to them.
            if four.is_normal() && (1e-30..1e30).contains(&eight.abs()) {
                numbers.push((four, eight));
            }
        }
        numbers
    }

    /// A number picked in the grid finds the rows that have it and no others, though the grid
    /// may show it rounded, and is told from those above it and below: as a filter's number has
    /// to be what the column can hold. The Filters panel reads each condition back and writes
    /// the same again. SQLite always; each server when its variable names a test server and
    /// `OTTOSQL_TEST_WRITE=1`. (DuckDB's are in its driver's tests, and ClickHouse's too, which
    /// do this on both of its versions.)
    #[tokio::test(flavor = "multi_thread")]
    async fn a_number_picked_in_the_grid_finds_its_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("numbers.sqlite");
        std::fs::write(&path, "").unwrap();
        let mut sides = vec![(sqlite_cfg(&path), None)];
        if std::env::var("OTTOSQL_TEST_WRITE").as_deref() == Ok("1") {
            for (var, driver) in [
                ("OTTOSQL_TEST_PG_WRITE", Driver::Postgres),
                ("OTTOSQL_TEST_MYSQL", Driver::Mysql),
                ("OTTOSQL_TEST_MARIADB", Driver::Mariadb),
            ] {
                let Ok(spec) = std::env::var(var) else { continue };
                let (config, password) = server_from_spec(&spec, driver);
                sides.push((config, Some(password)));
            }
        }
        let each = sides.into_iter().map(|(config, password)| async move {
            let (session, probe) = open(&config, password).await.unwrap_or_else(|f| panic!("{f:?}"));
            numbers_find_their_rows(&session, &probe.server).await;
            session.close().await;
        });
        futures_util::future::join_all(each).await;
    }

    /// The same of numbers in a filter the AI wrote, which it writes plain, beside this table's
    /// columns and those of one a key points at. (DuckDB's is in its driver's tests.)
    #[tokio::test(flavor = "multi_thread")]
    async fn a_number_the_ai_wrote_finds_its_rows() {
        use crate::db::dialect::Dialect;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("parts.sqlite");
        std::fs::write(&path, "").unwrap();
        let mut sides = vec![(sqlite_cfg(&path), None)];
        if std::env::var("OTTOSQL_TEST_WRITE").as_deref() == Ok("1") {
            for (var, driver) in [
                ("OTTOSQL_TEST_PG_WRITE", Driver::Postgres),
                ("OTTOSQL_TEST_MYSQL", Driver::Mysql),
                ("OTTOSQL_TEST_MARIADB", Driver::Mariadb),
            ] {
                let Ok(spec) = std::env::var(var) else { continue };
                let (config, password) = server_from_spec(&spec, driver);
                sides.push((config, Some(password)));
            }
        }
        let each = sides.into_iter().map(|(config, password)| async move {
            let (session, probe) = open(&config, password).await.unwrap_or_else(|f| panic!("{f:?}"));
            let d = session.dialect();
            let (single, double) = match d {
                Dialect::Postgres => ("real", "double precision"),
                Dialect::Mysql => ("float", "double"),
                Dialect::Sqlite => ("REAL", "REAL"),
                Dialect::Duckdb | Dialect::Clickhouse => unreachable!("its driver's tests"),
            };
            let drops =
                ["ottosql_ai_parts", "ottosql_ai_suppliers"].map(|t| format!("DROP TABLE IF EXISTS {t}"));
            let mut console = session.console().await.unwrap();
            for sql in drops.iter().cloned().chain(values::tests::parts(single, double)) {
                query::run(&mut console, &sql, None).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
            }
            let reader = session.read_only();
            let tables = browse::tables(&session).await.unwrap();
            let table = &tables.iter().find(|t| t.table.name == "ottosql_ai_parts").unwrap().table;
            // As this server takes them, and as one too old for a cast does.
            for float_casts in [true, false] {
                let can = can::Can { float_casts, ..session.can() };
                let wrong =
                    values::tests::numbers_find_their_rows(&reader, table.schema.as_deref(), can).await;
                assert_eq!(wrong > 8, d != Dialect::Sqlite, "{}: {wrong} needed it", probe.server);
            }
            for sql in &drops {
                query::run(&mut console, sql, None).await.unwrap();
            }
            console.discard();
            reader.close().await;
            session.close().await;
        });
        futures_util::future::join_all(each).await;
    }

    pub(super) async fn numbers_find_their_rows(session: &Session, server: &str) {
        use crate::db::dialect::Dialect;
        use crate::workspace::filters::{FilterColumn, read_rows, rows_sql, value_conditions};

        const TABLE: &str = "ottosql_picked_numbers";
        let d = session.dialect();
        let mysql = d == Dialect::Mysql;
        let casts_to_float = mysql || d == Dialect::Clickhouse;
        let mut console = session.console().await.unwrap();
        let columns = match d {
            Dialect::Postgres => vec![("f", "real"), ("d", "double precision")],
            Dialect::Mysql => vec![
                ("f", "float"),
                ("d", "double"),
                ("two", "float(10,2)"),
                ("plus", "float unsigned"),
                ("filled", "float unsigned zerofill"),
            ],
            Dialect::Sqlite => vec![("f", "REAL"), ("d", "REAL")],
            Dialect::Clickhouse => vec![("f", "Nullable(Float32)"), ("d", "Nullable(Float64)")],
            Dialect::Duckdb => unreachable!("its driver's tests"),
        };
        let columns_sql: Vec<String> = columns.iter().map(|(name, of)| format!("{name} {of}")).collect();
        let rows: Vec<String> = numbers()
            .into_iter()
            .enumerate()
            .map(|(id, (four, eight))| {
                let (four, two) = (f64::from(four), eight % 1e7);
                let mut row = format!("({id}, {four:?}, {eight:?}");
                if mysql {
                    row += &format!(", {two:.2}, {:?}, {:?}", four.abs(), four.abs());
                }
                row + ")"
            })
            .collect();
        let nulls = vec!["NULL"; columns.len()].join(", ");
        for sql in [
            format!("DROP TABLE IF EXISTS {TABLE}"),
            format!("CREATE TABLE {TABLE} (id int PRIMARY KEY, {})", columns_sql.join(", ")),
            format!("INSERT INTO {TABLE} VALUES {}, (1000, {nulls})", rows.join(", ")),
        ] {
            query::run(&mut console, &sql, None).await.unwrap_or_else(|e| panic!("{server}: {sql}: {e:?}"));
        }

        // The database's own word for what each is.
        let exact = |name: &str| match d {
            Dialect::Sqlite => format!("printf('%!.17g', {name})"),
            Dialect::Mysql => format!("{name} + 0e0"),
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => {
                format!("CAST({name} AS double precision)")
            }
        };
        let exact: Vec<String> = columns.iter().map(|(name, _)| exact(name)).collect();
        let sql = format!("SELECT {} FROM {TABLE} WHERE id < 1000 ORDER BY id", exact.join(", "));
        let told = query::run(&mut console, &sql, None).await.unwrap();
        let are = |col: usize| -> Vec<f64> {
            told.rows.iter().map(|row| row[col].as_deref().unwrap().parse().unwrap()).collect()
        };

        let table = browse::tables(session).await.unwrap().into_iter().find(|t| t.table.name == TABLE);
        let table = table.unwrap().table;
        let shape = browse::shape(session, &table, None).await.unwrap();
        let page = browse::page(session, &table, &shape, 0, 100, None).await.unwrap();
        let reader = session.read_only();
        let (mut rounded, mut cast) = (0, 0);
        // As this server takes it, and as one too old for a cast does.
        for casts in [true, false].into_iter().take(if casts_to_float { 2 } else { 1 }) {
            let can = can::Can { float_casts: casts, ..session.can() };
            let of: Vec<_> = shape.columns.iter().map(|c| FilterColumn::new(d, can, c, None)).collect();
            for (col, (name, type_name)) in columns.iter().enumerate() {
                let are = are(col);
                for (row, is) in page.iter().zip(&are) {
                    let picked = shape.copied(d, row, col + 1).unwrap();
                    rounded += usize::from(row[col + 1].as_deref() != Some(&picked.text));
                    let column = of[col + 1].clone().holding(picked.form);
                    let conditions = value_conditions(d, &column, Some(&picked.text));
                    let counts = [
                        are.iter().filter(|n| *n == is).count(),
                        are.iter().filter(|n| *n != is).count(),
                        are.iter().filter(|n| *n > is).count(),
                        are.iter().filter(|n| *n < is).count(),
                    ];
                    assert_eq!(conditions.len(), counts.len());
                    for (condition, count) in conditions.iter().zip(counts) {
                        cast += usize::from(condition.contains("CAST"));
                        let mut left = None;
                        // Nothing is said when it takes too long, as one of these hundreds can on a
                        // busy computer: it's asked again. A count that's wrong isn't.
                        for _ in 0..5 {
                            let said =
                                browse::count_rows(&reader, &table, condition, &stop::Stop::new()).await;
                            left = said.unwrap_or_else(|f| panic!("{server}: {condition}: {}", f.message));
                            if left.is_some() {
                                break;
                            }
                        }
                        assert_eq!(
                            left,
                            Some(count as u64),
                            "{server}: {name} {type_name}: {condition}: {is:?}"
                        );
                        let (mut read, any) =
                            read_rows(condition, d, &of).unwrap_or_else(|| panic!("{condition}"));
                        // By what's in its boxes, as it's written once it's changed.
                        read.iter_mut().for_each(|row| row.words = None);
                        assert_eq!(rows_sql(&read, any, d, &of), *condition, "{server}");
                    }
                }
            }
        }
        // The grid did round some, and the FLOATs did need their cast.
        let shows_all = matches!(d, Dialect::Postgres | Dialect::Clickhouse);
        assert_eq!(rounded > 20, !shows_all, "{server}: {rounded}");
        assert_eq!(cast > 100, casts_to_float, "{server}: {cast}");
        query::run(&mut console, &format!("DROP TABLE {TABLE}"), None).await.unwrap();
        console.discard();
        reader.close().await;
    }

    /// Values of every kind, some written alike: as a number, as text and as bytes.
    const OF_EVERY_KIND: [&str; 34] = [
        "5",
        "5.0",
        "'5'",
        "'5.0'",
        "X'35'",
        "10.0",
        "'10.0'",
        "-3",
        "0",
        "0.1 + 0.2",
        "0.3",
        "'0.3'",
        "1000",
        "'1e3'",
        "9007199254740993",
        "9223372036854775807",
        "1e300",
        "9e999",
        "-9e999",
        "'Inf'",
        "'007'",
        "'+14155550100'",
        "'abc'",
        "'it''s'",
        "'''5'''",
        "' 5'",
        "''",
        "'true'",
        "'0x35'",
        "'X''35'''",
        "X''",
        "X'FF'",
        "CAST(X'FF' AS TEXT)",
        "NULL",
    ];

    /// A value picked in the grid finds the rows that have it and no others, whatever it is and
    /// whatever its column's for, by SQLite's own word: 5 and '5' are two values where a column
    /// has no type, as what a view works out hasn't, and one was looked for as the other (until
    /// 2026-12-25). The Filters panel reads each condition back and writes one that finds the
    /// same.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_value_picked_in_sqlite_finds_its_row_whatever_its_column() {
        use crate::db::bytes::Form;
        use crate::db::dialect::Dialect;
        use crate::workspace::filters::{Condition, FilterColumn, Op, read_rows, rows_sql, value_conditions};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("anything.sqlite");
        std::fs::write(&path, "").unwrap();
        let (session, _) = open(&sqlite_cfg(&path), None).await.unwrap();
        let mut console = session.console().await.unwrap();
        let all = ["none", "bytes", "whatever", "words", "whole", "part", "amount", "day", "yes"];
        let rows: Vec<String> = OF_EVERY_KIND
            .iter()
            .enumerate()
            .map(|(id, value)| format!("({id}, {})", vec![*value; all.len()].join(", ")))
            .collect();
        for sql in [
            "CREATE TABLE typed (id INTEGER PRIMARY KEY, none, bytes BLOB, whatever ANY, words TEXT, \
             whole INTEGER, part REAL, amount NUMERIC, day DATE, yes BOOLEAN)"
                .to_owned(),
            format!("INSERT INTO typed VALUES {}", rows.join(", ")),
            "CREATE TABLE strict (id INTEGER PRIMARY KEY, whatever ANY) STRICT".to_owned(),
            "INSERT INTO strict SELECT id, none FROM typed".to_owned(),
            "CREATE VIEW worked AS SELECT id, none AS same, CASE WHEN id >= 0 THEN none END AS out, \
             id * 2.5 AS total, upper(words) AS upper, CAST(words AS INTEGER) AS cast_to FROM typed"
                .to_owned(),
            "CREATE VIEW joined AS SELECT id, words AS either FROM typed UNION ALL SELECT id + 100, whole \
             FROM typed UNION ALL SELECT id + 200, none FROM typed"
                .to_owned(),
            "CREATE VIEW counted AS SELECT min(id) AS id, words, count(*) AS n, sum(whole) AS whole, \
             avg(part) AS part FROM typed WHERE part < 1e18 GROUP BY words"
                .to_owned(),
            "CREATE TABLE made AS SELECT id, none, out, total FROM worked JOIN typed USING (id)".to_owned(),
        ] {
            query::run(&mut console, &sql, None).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }

        let d = Dialect::Sqlite;
        let tables = browse::tables(&session).await.unwrap();
        let mut picked = 0;
        for (name, of_anything) in [
            ("typed", &["none", "bytes", "whatever"][..]),
            ("strict", &["whatever"]),
            ("worked", &["same", "out", "total", "upper"]),
            ("joined", &["either"]),
            ("counted", &["id", "n", "whole", "part"]),
            ("made", &["none", "out", "total"]),
        ] {
            let table = &tables.iter().find(|t| t.table.name == name).unwrap().table;
            let shape = browse::shape(&session, table, None).await.unwrap();
            let page = browse::page(&session, table, &shape, 0, 200, None).await.unwrap();
            let anything: Vec<&str> =
                shape.columns.iter().filter(|c| d.keeps_as_written(c)).map(|c| c.name.as_str()).collect();
            assert_eq!(anything, of_anything, "{name}");
            let of: Vec<_> =
                shape.columns.iter().map(|c| FilterColumn::new(d, session.can(), c, None)).collect();
            for (col, column) in shape.columns.iter().enumerate() {
                let own = d.quote(&column.name);
                for row in &page {
                    let id = row[0].as_deref().unwrap();
                    let Some(value) = shape.copied(d, row, col) else {
                        let conditions = value_conditions(d, &of[col], None);
                        assert_eq!(conditions.len(), 2);
                        continue;
                    };
                    // Its `true` is the number 1, and the word isn't found by it (TODO.md).
                    if column.name == "yes" && value.text == "true" {
                        continue;
                    }
                    let cell = of[col].clone().holding(value.form);
                    let conditions = value_conditions(d, &cell, Some(&value.text));
                    if of_anything.contains(&column.name.as_str()) {
                        let offered = if value.form == Form::Number { 4 } else { 2 };
                        assert_eq!(conditions.len(), offered, "{name}.{own} {value:?}");
                    }
                    // What it reads back as, where a box has it, beside the condition itself and
                    // what SQLite makes of comparing the column with its own value in this row.
                    let mut counts = Vec::new();
                    for (condition, op) in conditions.iter().zip(["=", "<>", ">", "<"]) {
                        let read = read_rows(condition, d, &of);
                        // Boxes can't have bytes but where a column's for them, and these columns'
                        // text isn't told from the number there.
                        let has = match value.form {
                            Form::Number => true,
                            Form::Text => of_anything.contains(&column.name.as_str()),
                            Form::Bytes | Form::Garbled => false,
                        };
                        assert!(read.is_some() || !has, "{condition}");
                        let again = read.filter(|_| has).map_or(condition.clone(), |(mut rows, any)| {
                            // By what's in its boxes, as it's written once it's changed.
                            rows.iter_mut().for_each(|row| row.words = None);
                            assert!(of[col].ops().contains(&rows[0].op), "{condition}");
                            rows_sql(&rows, any, d, &of)
                        });
                        if of_anything.contains(&column.name.as_str()) {
                            assert_eq!(again, *condition);
                        }
                        // Which parts of a UNION make text of a number isn't SQLite's to say, so
                        // of its rows only the value's own is certain.
                        let own_row =
                            if name == "joined" { format!("id = {id} AND ") } else { String::new() };
                        let from = format!("SELECT count(*) FROM {name} WHERE {own_row}");
                        let itself = format!("(SELECT {own} FROM {name} WHERE id = {id})");
                        counts.push(format!(
                            "({from} {condition}), ({from} {again}), ({from} {own} {op} {itself})"
                        ));
                    }
                    let sql = format!("SELECT {}", counts.join(", "));
                    let told =
                        query::run(&mut console, &sql, None).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
                    for (of_op, condition) in told.rows[0].chunks(3).zip(&conditions) {
                        assert_eq!(of_op[0], of_op[2], "{name}: {condition}: {value:?}");
                        assert_eq!(of_op[1], of_op[2], "{name}: {condition}, from its box: {value:?}");
                    }
                    assert_ne!(told.rows[0][0].as_deref(), Some("0"), "{name}: {}", conditions[0]);
                    picked += 1;
                }
            }
        }
        assert!(picked > 600, "{picked}");

        // And what's typed in the panel, by the places of the values it finds.
        let table = &tables.iter().find(|t| t.table.name == "typed").unwrap().table;
        let shape = browse::shape(&session, table, None).await.unwrap();
        let of: Vec<_> = shape.columns.iter().map(|c| FilterColumn::new(d, session.can(), c, None)).collect();
        for (typed, finds) in [
            ("5", &["5", "5.0"][..]),
            ("5.0", &["5", "5.0"]),
            ("'5'", &["'5'"]),
            ("'5.0'", &["'5.0'"]),
            ("10", &["10.0"]),
            ("1e3", &["1000"]),
            ("'1e3'", &["'1e3'"]),
            ("9e999", &["9e999"]),
            ("Inf", &["'Inf'"]),
            ("007", &["'007'"]),
            ("+14155550100", &["'+14155550100'"]),
            ("abc", &["'abc'"]),
            ("it's", &["'it''s'"]),
            ("'''5'''", &["'''5'''"]),
            ("' 5'", &["' 5'"]),
            ("''", &["''"]),
            ("'0x35'", &["'0x35'"]),
            ("7", &[]),
        ] {
            for column in ["none", "bytes", "whatever"] {
                let condition = Condition {
                    column: column.into(),
                    op: Op::Equal,
                    value: typed.into(),
                    second: String::new(),
                    words: None,
                };
                let sql = condition.sql(d, &of).unwrap();
                let sql = format!("SELECT id FROM typed WHERE {sql} ORDER BY id");
                let told = query::run(&mut console, &sql, None).await.unwrap();
                let found: Vec<&str> = told
                    .rows
                    .iter()
                    .map(|row| OF_EVERY_KIND[row[0].as_deref().unwrap().parse::<usize>().unwrap()])
                    .collect();
                // Outside a strict table, ANY is a type like any other, and makes numbers of text.
                if column != "whatever" {
                    assert_eq!(found, finds, "{sql}");
                } else {
                    assert!(finds.iter().all(|value| found.contains(value)), "{sql}: {found:?}");
                }
            }
        }
        console.discard();
        session.close().await;
    }

    #[test]
    fn mysql_versions_are_named() {
        assert_eq!(mysql_server_name("8.0.36-0ubuntu0.22.04.1"), "MySQL 8.0.36");
        assert_eq!(mysql_server_name("11.4.2-MariaDB-ubu2404"), "MariaDB 11.4.2");
        assert_eq!(mysql_server_name("5.5.5-10.11.6-MariaDB"), "MariaDB 10.11.6");
        assert_eq!(mysql_server_name("8.4.2"), "MySQL 8.4.2");
    }

    #[test]
    fn a_server_s_version_says_whether_it_casts_to_float() {
        for (raw, casts) in [
            ("8.0.17", true),
            ("8.0.36-0ubuntu0.22.04.1", true),
            ("8.4.13", true),
            ("10.0.1", true),
            ("8.0.16", false),
            ("5.7.44-log", false),
            // TiDB, which answers as MySQL.
            ("8.0.11-TiDB-v7.5.1", false),
            ("10.4.5-MariaDB", true),
            ("10.11.19-MariaDB-ubu2204", true),
            ("11.8.9-MariaDB-ubu2404", true),
            ("10.4.4-MariaDB", false),
            ("10.3.39-MariaDB-0+deb10u1", false),
            ("", false),
            ("unknown", false),
        ] {
            assert_eq!(casts_to_float(&mysql_server_name(raw)), casts, "{raw}");
        }
    }

    #[test]
    fn a_server_s_version_says_whether_it_renames_by_name_alone() {
        for (driver, server, renames) in [
            (Driver::Mariadb, "MariaDB 10.3.39", false),
            (Driver::Mariadb, "MariaDB 10.4.34", false),
            (Driver::Mariadb, "MariaDB 10.5.1", false),
            (Driver::Mariadb, "MariaDB 10.5.2", true),
            (Driver::Mariadb, "MariaDB 11.8.9", true),
            // The server says what it is, whichever was picked in the form.
            (Driver::Mysql, "MariaDB 10.4.34", false),
            (Driver::Mariadb, "MySQL 8.4.2", true),
            (Driver::Mysql, "MySQL 8.0.16", true),
            // TiDB's, and one that can't be read, which every server's way is right for.
            (Driver::Mysql, "MySQL 8.0.11", true),
            (Driver::Mysql, "MySQL unknown", false),
            (Driver::Postgres, "PostgreSQL 12.0", true),
            (Driver::Sqlite, "SQLite 3.46.0", true),
            (Driver::Duckdb, "DuckDB 1.4.0", true),
        ] {
            assert_eq!(renames_by_name(driver, server), renames, "{server}");
        }
    }

    #[tokio::test]
    async fn sqlite_probe_reports_version_and_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shop.sqlite3");
        let opts = SqliteConnectOptions::new().filename(&path).create_if_missing(true);
        let mut conn = SqliteConnection::connect_with(&opts).await.unwrap();
        sqlx::query("CREATE TABLE orders (id INTEGER PRIMARY KEY)").execute(&mut conn).await.unwrap();
        conn.close().await.unwrap();

        let probe = test(&sqlite_cfg(&path), None).await.unwrap();
        assert!(probe.server.starts_with("SQLite 3."), "{}", probe.server);
        assert_eq!(probe.detail.as_deref(), Some("1 table"));

        let (session, _) = open(&sqlite_cfg(&path), None).await.unwrap();
        session.close().await;
    }

    /// What Test and Connect say of a DuckDB file, opened either way.
    #[tokio::test]
    async fn duckdb_s_probe_reports_version_and_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shop.duckdb");
        let make = "CREATE TABLE orders(id INTEGER); CREATE VIEW seen AS FROM orders; CREATE SCHEMA app; \
                    CREATE TABLE app.plans(id INTEGER)";
        duckdb::Connection::open(&path).unwrap().execute_batch(make).unwrap();
        let mut config = file_cfg(Driver::Duckdb, &path);
        for changes in [false, true] {
            config.file.allow_changes = changes;
            let probe = test(&config, None).await.unwrap();
            assert_eq!(probe.server, "DuckDB 2.0.1");
            assert_eq!(probe.detail.as_deref(), Some("2 tables"));
            assert_eq!(probe.database, None);
        }
        // Test lets go of it, so it can be opened the other way after.
        let (session, _) = open(&config, None).await.unwrap();
        session.close().await;
        assert!(!duckdb_driver::has(&path));
    }

    #[tokio::test]
    async fn a_missing_file_is_caught_before_connecting() {
        let dir = tempfile::tempdir().unwrap();
        for (driver, says) in [(Driver::Sqlite, "No SQLite file at"), (Driver::Duckdb, "No DuckDB file at")] {
            let path = dir.path().join("nope.db");
            let err = test(&file_cfg(driver, &path), None).await.unwrap_err();
            assert!(err.message.starts_with(says), "{err:?}");
            assert!(open(&file_cfg(driver, &path), None).await.is_err());
            assert!(!path.exists(), "{driver:?} made one");
        }
    }

    #[tokio::test]
    async fn refused_port_names_the_cause() {
        // Bind then drop a listener to get a port nothing is listening on.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut d = Draft::new();
        d.host = "127.0.0.1".into();
        d.port = port.to_string();
        d.user = "otto".into();
        d.timeout = "10".into();
        let cfg = d.to_config(false).unwrap();
        let err = test(&cfg, None).await.unwrap_err();
        assert_eq!(err.message, format!("Connection refused by 127.0.0.1:{port}"));

        // Opening must fail just as fast and as precisely, not retry until the pool's 10 s timeout.
        // Windows says a connection was refused only after about 2 s of its own retries, so the
        // bound sits between that and the timeout.
        let started = Instant::now();
        let err = open(&cfg, None).await.err().unwrap();
        assert_eq!(err.message, format!("Connection refused by 127.0.0.1:{port}"));
        assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
    }

    /// A user goes as typed; an empty one, saved before the form asked for
    /// one, as it is, not as $PGUSER or the computer's login name (2026-12-18).
    #[test]
    fn the_user_goes_as_typed_even_empty() {
        let mut d = Draft::new();
        d.user = "otto".into();
        let mut cfg = d.to_config(false).unwrap();
        assert_eq!(pg_options(&cfg, None).get_username(), "otto");
        cfg.server.user.clear();
        assert_eq!(pg_options(&cfg, None).get_username(), "");
    }

    #[tokio::test]
    async fn a_socket_isn_t_a_way_to_clickhouse() {
        let mut d = Draft::new();
        d.set_driver(Driver::Clickhouse);
        d.host = "/var/run/clickhouse.sock".into();
        let refused = test(&d.to_config(false).unwrap(), None).await.unwrap_err();
        assert_eq!(refused.message, "ClickHouse can't be reached through a Unix socket");
        assert!(refused.hint.unwrap().contains("8123"));
    }

    #[tokio::test]
    async fn what_can_t_work_over_ssh_says_so_before_trying() {
        let refused = |change: fn(&mut Draft)| async move {
            let mut d = Draft::new();
            d.user = "otto".into();
            d.ssh_enabled = true;
            d.ssh_host = "127.0.0.1".into();
            d.ssh_port = "1".into();
            change(&mut d);
            test(&d.to_config(false).unwrap(), None).await.unwrap_err().message
        };
        let socket = refused(|d| d.host = "/var/run/postgresql".into()).await;
        assert_eq!(socket, "A Unix socket can't be reached over SSH");
        let name = "Checking the certificate's host name doesn't work over SSH";
        assert_eq!(refused(|d| d.pg_ssl = PgSsl::VerifyFull).await, name);
        let mysql = |d: &mut Draft| {
            d.set_driver(Driver::Mysql);
            d.database = "shop".into();
            d.my_tls = MyTls::VerifyIdentity;
        };
        assert_eq!(refused(mysql).await, name);
        // The less strict ones get as far as trying.
        let tried = refused(|d| d.pg_ssl = PgSsl::VerifyCa).await;
        assert!(tried.starts_with("Connection refused by the SSH server"), "{tried}");
    }
}
