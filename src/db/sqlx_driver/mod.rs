//! The driver for the databases sqlx talks to: PostgreSQL, MySQL, MariaDB and
//! SQLite (reports/DuckDB and more databases.md, step 1). Each action is the code
//! each feature used to run on the pools itself, moved here as it was.

mod batch;
mod browse;
mod catalog;
mod check;
mod console;
mod export;
mod import;
mod opening;
mod rows;
mod stop;
mod write;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use futures_util::future::BoxFuture;
use sqlx::Row as _;
use sqlx::mysql::MySqlPool;
use sqlx::postgres::PgPool;
use sqlx::sqlite::SqlitePool;

use self::console::try_once;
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
use super::{Failure, Flavor, READERS, TestPool, confirmed, pg_read_only};

/// The pool of whichever database it's connected to.
#[derive(Clone)]
pub(crate) enum Pools {
    Postgres(PgPool),
    Mysql(MySqlPool, Flavor),
    Sqlite(SqlitePool),
}

impl Pools {
    pub(crate) fn dialect(&self) -> Dialect {
        match self {
            Pools::Postgres(_) => Dialect::Postgres,
            Pools::Mysql(..) => Dialect::Mysql,
            Pools::Sqlite(_) => Dialect::Sqlite,
        }
    }
}

/// A session's connections, by way of sqlx.
pub(crate) struct SqlxDriver {
    pub(crate) pools: Pools,
    /// What can be done on them. Not a change on a SQLite file opened read-only, nor on
    /// the read-only side's.
    pub(crate) can: Can,
}

impl Driver for SqlxDriver {
    fn dialect(&self) -> Dialect {
        self.pools.dialect()
    }

    fn can(&self) -> Can {
        self.can
    }

    fn catalog(&self) -> &dyn Catalog {
        self
    }

    fn server(&self) -> &'static str {
        match &self.pools {
            Pools::Postgres(_) => "PostgreSQL",
            Pools::Mysql(_, flavor) => flavor.name(),
            Pools::Sqlite(_) => "SQLite",
        }
    }

    fn read_only(&self) -> Arc<dyn Driver> {
        let pools = match &self.pools {
            Pools::Postgres(pool) => {
                // Set as it connects, so no statement ever runs without it.
                let options = pg_read_only((*pool.connect_options()).clone());
                Pools::Postgres(
                    pool.options()
                        .clone()
                        .max_connections(READERS)
                        .after_connect(|conn, _| {
                            Box::pin(async move {
                                // Unprepared: behind a pooler that doesn't keep prepared
                                // statements, a failing check here is retried until the
                                // pool's time limit and said as a lost connection, where
                                // the reads after it say what's wrong (2026-12-19).
                                let on: String = sqlx::raw_sql("SHOW transaction_read_only")
                                    .fetch_one(&mut *conn)
                                    .await?
                                    .try_get(0)?;
                                confirmed(on == "on")
                            })
                        })
                        .connect_lazy_with(options),
                )
            }
            Pools::Mysql(pool, flavor) => {
                // MariaDB before 11.1 knows it only by its old name.
                let ask = match flavor {
                    Flavor::Mysql => "SELECT @@session.transaction_read_only",
                    Flavor::Mariadb => "SELECT @@session.tx_read_only",
                };
                Pools::Mysql(
                    pool.options()
                        .clone()
                        .max_connections(READERS)
                        .after_connect(move |conn, _| {
                            Box::pin(async move {
                                sqlx::raw_sql("SET SESSION TRANSACTION READ ONLY")
                                    .execute(&mut *conn)
                                    .await?;
                                let on: i64 = sqlx::query_scalar(ask).fetch_one(&mut *conn).await?;
                                confirmed(on == 1)
                            })
                        })
                        .connect_lazy_with((*pool.connect_options()).clone()),
                    *flavor,
                )
            }
            Pools::Sqlite(pool) => {
                // The file is opened read-only, so turning query_only off wouldn't help either.
                let options = (*pool.connect_options()).clone().read_only(true).pragma("query_only", "ON");
                Pools::Sqlite(
                    pool.options()
                        .clone()
                        .max_connections(READERS)
                        .after_connect(|conn, _| {
                            Box::pin(async move {
                                let on: i64 =
                                    sqlx::query_scalar("PRAGMA query_only").fetch_one(&mut *conn).await?;
                                confirmed(on == 1)
                            })
                        })
                        .connect_lazy_with(options),
                )
            }
        };
        Arc::new(SqlxDriver { pools, can: self.can.read_only() })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            match &self.pools {
                Pools::Postgres(pool) => pool.close().await,
                Pools::Mysql(pool, _) => pool.close().await,
                Pools::Sqlite(pool) => pool.close().await,
            }
        })
    }

    fn reaches(&self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            async fn took<C: sqlx::Connection>(conn: Result<C, sqlx::Error>) -> bool {
                let Ok(conn) = conn else { return false };
                let _ = conn.close().await;
                true
            }
            match &self.pools {
                Pools::Postgres(pool) => took(try_once(pool).await).await,
                Pools::Mysql(pool, _) => took(try_once(pool).await).await,
                Pools::Sqlite(pool) => took(try_once(pool).await).await,
            }
        })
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
        Box::pin(browse::page(&self.pools, sql, limit, offset, width, stop, reading.map(|how| how.begin)))
    }

    fn count<'a>(
        &'a self,
        sql: String,
        stop: &'a Stop,
        reading: Option<&'static str>,
    ) -> BoxFuture<'a, Result<i64, Failure>> {
        Box::pin(browse::count(&self.pools, sql, stop, reading))
    }

    fn opening(&self) -> Option<BoxFuture<'_, Result<Box<dyn Opening>, Failure>>> {
        match &self.pools {
            Pools::Postgres(pool) => Some(Box::pin(opening::on_postgres(pool))),
            Pools::Mysql(pool, flavor) => Some(Box::pin(opening::on_mysql(pool, *flavor))),
            // A file on this computer.
            Pools::Sqlite(_) => None,
        }
    }

    fn value(&self, sql: String, key: Vec<String>, limit: usize) -> BoxFuture<'_, Result<Found, Failure>> {
        Box::pin(browse::value(&self.pools, sql, key, limit))
    }

    fn stream<'a>(
        &'a self,
        reading: Reading,
        sql: String,
        raw: bool,
        stop: &'a Stop,
        each: Each<'a>,
    ) -> BoxFuture<'a, Result<u64, Failure>> {
        Box::pin(export::stream(&self.pools, reading.begin, sql, raw, stop, each))
    }

    fn lookup(&self, sql: String) -> BoxFuture<'_, Result<Vec<Vec<String>>, Failure>> {
        Box::pin(import::lookup(&self.pools, sql))
    }

    fn import<'a>(
        &'a self,
        load: &'a Load,
        stop: &'a AtomicBool,
        progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> BoxFuture<'a, Result<u64, Refused>> {
        Box::pin(import::import(&self.pools, self.dialect(), load, stop, progress))
    }

    fn check<'a>(
        &'a self,
        sql: &'a str,
        keep: usize,
        check: Check,
        within: Duration,
    ) -> BoxFuture<'a, Result<Outcome, Unanswered>> {
        Box::pin(check::check(&self.pools, sql, keep, check, within))
    }

    fn commit<'a>(
        &'a self,
        edits: &'a [Statement],
        schema: &'a [SchemaRun],
        _watch: &'a Watch,
    ) -> BoxFuture<'a, Result<(), CommitFailure>> {
        Box::pin(write::commit(&self.pools, edits, schema))
    }

    fn console(&self) -> BoxFuture<'_, Result<Box<dyn Connection>, Failure>> {
        Box::pin(console::open(&self.pools))
    }

    fn test_pool(&self) -> Option<TestPool<'_>> {
        Some(match &self.pools {
            Pools::Postgres(pool) => TestPool::Postgres(pool),
            Pools::Mysql(pool, _) => TestPool::Mysql(pool),
            Pools::Sqlite(pool) => TestPool::Sqlite(pool),
        })
    }
}
