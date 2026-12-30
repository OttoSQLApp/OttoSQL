//! Stopping a query on each of sqlx's databases. PostgreSQL and MySQL are told on
//! a connection of its own: the pool may be full of the queries being stopped,
//! and asking there would wait for them. Each is told through the pool its query
//! ran by way of, so through its SSH tunnel too.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::future::BoxFuture;
use sqlx::mysql::{MySqlConnection, MySqlPool};
use sqlx::postgres::{PgConnection, PgPool};
use sqlx::sqlite::{SqliteConnection, SqlitePool};
use sqlx::{AssertSqlSafe, ConnectOptions as _, Connection as _, Row as _};

use crate::db::driver::Target;

/// SQLite checks whether to carry on once in this many steps of its machine.
const SQLITE_CHECK_EVERY: i32 = 1_000;

/// A PostgreSQL connection's server process.
struct Backend {
    pool: PgPool,
    pid: i32,
}

impl Target for Backend {
    fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
        let told = async move {
            let (pool, pid) = (&self.pool, &self.pid);
            let mut conn = pool.connect_options().connect().await?;
            sqlx::query("SELECT pg_cancel_backend($1)").bind(*pid).execute(&mut conn).await?;
            conn.close().await
        };
        Box::pin(async move { told.await.map_err(|e: sqlx::Error| e.to_string()) })
    }

    fn over(&self) {}
}

/// A MySQL or MariaDB connection, by its id.
struct Thread {
    pool: MySqlPool,
    id: u64,
}

impl Target for Thread {
    fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
        let told = async move {
            let (pool, id) = (&self.pool, self.id);
            let mut conn = pool.connect_options().connect().await?;
            sqlx::raw_sql(AssertSqlSafe(format!("KILL QUERY {id}"))).execute(&mut conn).await?;
            conn.close().await
        };
        Box::pin(async move { told.await.map_err(|e: sqlx::Error| e.to_string()) })
    }

    fn over(&self) {}
}

/// What a SQLite connection looks at as it goes; put back once its query's over,
/// or it would stop the next.
struct Flag(Arc<AtomicBool>);

impl Target for Flag {
    fn stop(&self) -> BoxFuture<'_, Result<(), String>> {
        self.0.store(true, Ordering::Relaxed);
        Box::pin(async { Ok(()) })
    }

    fn over(&self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

pub(super) async fn postgres_target(
    pool: &PgPool,
    conn: &mut PgConnection,
) -> Result<Arc<dyn Target>, sqlx::Error> {
    // Unprepared, which takes one trip.
    let pid: i32 = sqlx::raw_sql("SELECT pg_backend_pid()").fetch_one(&mut *conn).await?.try_get(0)?;
    Ok(Arc::new(Backend { pool: pool.clone(), pid }))
}

pub(super) async fn mysql_target(
    pool: &MySqlPool,
    conn: &mut MySqlConnection,
) -> Result<Arc<dyn Target>, sqlx::Error> {
    // MariaDB 10.2 gives it as signed.
    let id: u64 =
        sqlx::raw_sql("SELECT CAST(CONNECTION_ID() AS UNSIGNED)").fetch_one(&mut *conn).await?.try_get(0)?;
    Ok(Arc::new(Thread { pool: pool.clone(), id }))
}

pub(super) async fn sqlite_target(
    _pool: &SqlitePool,
    conn: &mut SqliteConnection,
) -> Result<Arc<dyn Target>, sqlx::Error> {
    let flag = Arc::new(AtomicBool::new(false));
    let seen = flag.clone();
    conn.lock_handle().await?.set_progress_handler(SQLITE_CHECK_EVERY, move || !seen.load(Ordering::Relaxed));
    Ok(Arc::new(Flag(flag)))
}
