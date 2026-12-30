//! Opening a table on one of sqlx's servers: what its columns are, then its first page and how
//! many rows it has, each in one trip on the one connection.

use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use sqlx::mysql::{MySqlDatabaseError, MySqlPool};
use sqlx::pool::PoolConnection;
use sqlx::postgres::PgPool;
use sqlx::{ColumnIndex, Database, Decode, Executor, MySql, Postgres, Row as _, Type};

use super::batch::ask_within;
use super::browse::texts;
use super::catalog::{mysql, postgres};
use crate::db::browse::TableRef;
use crate::db::catalog::ColumnsAndKey;
use crate::db::driver::{Counted, FirstPage, Opened, Opening};
use crate::db::{Failure, Flavor};

struct OnPostgres(PoolConnection<Postgres>);

struct OnMysql(PoolConnection<MySql>, Flavor);

pub(super) async fn on_postgres(pool: &PgPool) -> Result<Box<dyn Opening>, Failure> {
    Ok(Box::new(OnPostgres(pool.acquire().await.map_err(failed)?)))
}

pub(super) async fn on_mysql(pool: &MySqlPool, flavor: Flavor) -> Result<Box<dyn Opening>, Failure> {
    Ok(Box::new(OnMysql(pool.acquire().await.map_err(failed)?, flavor)))
}

impl Opening for OnPostgres {
    fn columns_and_key<'a>(
        &'a mut self,
        table: &'a TableRef,
    ) -> BoxFuture<'a, Result<ColumnsAndKey, Failure>> {
        Box::pin(postgres::columns_and_key_on(&mut self.0, table))
    }

    fn page_and_count(
        self: Box<Self>,
        page: Option<FirstPage>,
        count: String,
        within: Duration,
    ) -> BoxFuture<'static, Result<Opened, Failure>> {
        // Statements sent together are one transaction, which is all it lasts. What's set for the
        // page is put back for the count, which it would slow down.
        let settings = page.as_ref().map_or(&[][..], |page| page.settings);
        let limited = |select: String, limit: Duration, of_page: bool| {
            let set = |(name, value): &(&str, &str)| match of_page {
                true => format!("SET LOCAL {name} = {value}"),
                false => format!("SET LOCAL {name} TO DEFAULT"),
            };
            let timeout = format!("SET LOCAL statement_timeout = {}", limit.as_millis());
            settings.iter().map(set).chain([timeout, select]).collect()
        };
        Box::pin(both(self.0, page, count, within, limited))
    }
}

impl Opening for OnMysql {
    fn columns_and_key<'a>(
        &'a mut self,
        table: &'a TableRef,
    ) -> BoxFuture<'a, Result<ColumnsAndKey, Failure>> {
        Box::pin(mysql::columns_and_key_on(&mut self.0, self.1, table))
    }

    fn page_and_count(
        self: Box<Self>,
        page: Option<FirstPage>,
        count: String,
        within: Duration,
    ) -> BoxFuture<'static, Result<Opened, Failure>> {
        match self.1 {
            Flavor::Mysql => {
                let limited = |select: String, limit: Duration, _| {
                    let hint = format!("SELECT /*+ MAX_EXECUTION_TIME({}) */", limit.as_millis());
                    vec![select.replacen("SELECT", &hint, 1)]
                };
                Box::pin(both(self.0, page, count, within, limited))
            }
            Flavor::Mariadb => {
                // MariaDB 10.3 takes a second limit sent with the first for the connection's own,
                // and stops all that's run on it after, a commit too, unless it's put back between.
                let limited = |select: String, limit: Duration, _| {
                    let limit = limit.as_secs_f64();
                    vec![
                        "SET SESSION max_statement_time = DEFAULT".to_owned(),
                        format!("SET STATEMENT max_statement_time = {limit} FOR {select}"),
                    ]
                };
                Box::pin(both(self.0, page, count, within, limited))
            }
        }
    }
}

/// How long the first page is given: the columns wait for it, so one that's slow is asked for
/// once they show.
const PAGE_LIMIT: Duration = Duration::from_secs(1);
/// How many times over the count's limit to wait for both answers, which have to get here too.
const WAIT: u32 = 3;

/// [`Opening::page_and_count`], where `limited` is the statements that give a SELECT so long, the
/// SELECT last. It's told whether that's the page's.
async fn both<DB: Database>(
    mut conn: PoolConnection<DB>,
    page: Option<FirstPage>,
    count: String,
    within: Duration,
    limited: impl Fn(String, Duration, bool) -> Vec<String> + Send,
) -> Result<Opened, Failure>
where
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    usize: ColumnIndex<DB::Row>,
    for<'r> String: Decode<'r, DB> + Type<DB>,
    for<'r> i64: Decode<'r, DB> + Type<DB>,
{
    let (page, width) = page.map(|page| (limited(page.sql, PAGE_LIMIT, true), page.width)).unzip();
    let (page, count) = (page.unwrap_or_default(), limited(count, within, false));
    let (of_page, of_count) = (page.len(), count.len());
    let sql = [page, count].concat().join(";\n");
    let started = Instant::now();
    let (mut answers, all) = ask_within(&mut *conn, sql, within * WAIT).await;
    // Less, and it wasn't the count's own limit that ran out: the page's did, which before
    // PostgreSQL 13 is for all that's sent together.
    let in_full = started.elapsed() >= within;
    if !all {
        // With what's still to come on it.
        drop(conn.detach());
    }
    // The SELECT's, after an answer to each statement before it.
    let mut next = |statements: usize| {
        for _ in 1..statements {
            answers.rows()?;
        }
        answers.rows()
    };
    let uncounted = if in_full { Counted::TooLong } else { Counted::Unknown };
    let page = match width.map(|width| (next(of_page), width)) {
        Some((Ok(rows), width)) => Some(texts(&rows, width.all())?),
        Some((Err(e), _)) if ran_out(&e) => return Ok(Opened { page: None, count: uncounted }),
        Some((Err(e), _)) => return Err(failed(e)),
        None => None,
    };
    let count = match next(of_count) {
        Ok(rows) => {
            let n = rows.first().and_then(|row| row.try_get::<i64, _>(0).ok());
            n.map_or(Counted::Unknown, Counted::Rows)
        }
        Err(e) if ran_out(&e) => uncounted,
        Err(e) => {
            let failure = failed(e);
            if failure.broken {
                return Err(failure);
            }
            Counted::Unknown
        }
    };
    Ok(Opened { page, count })
}

/// Whether the server stopped it for the time it took.
fn ran_out(e: &sqlx::Error) -> bool {
    let Some(said) = e.as_database_error() else {
        // What `Answers` says when they stopped coming.
        return matches!(e, sqlx::Error::RowNotFound);
    };
    match said.try_downcast_ref::<MySqlDatabaseError>() {
        // MySQL says 3024, or 1317 of a count it splits among threads; MariaDB says 1969.
        Some(said) => matches!(said.number(), 1317 | 1969 | 3024),
        None => said.code().as_deref() == Some("57014"),
    }
}

fn failed(err: sqlx::Error) -> Failure {
    Failure::of(&err)
}
