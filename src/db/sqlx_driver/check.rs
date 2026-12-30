//! The AI's checks on sqlx's pools: one statement in a transaction rolled back
//! after, on a connection of its own, within a time limit.

use std::time::Duration;

use futures_util::TryStreamExt;
use sqlx::{AssertSqlSafe, Column as _, Connection as _, Either, Row as _};

use super::Pools;
use super::rows::{cell, collect};
use crate::db::check::{Check, Unanswered};
use crate::db::query::Outcome;
use crate::db::{Failure, Flavor};

/// Runs a statement whose result doesn't matter, such as BEGIN. A macro, as
/// a generic function over executors can't be sent to the runtime.
macro_rules! exec {
    ($conn:expr, $sql:expr) => {
        sqlx::raw_sql(AssertSqlSafe(String::from($sql))).execute($conn).await.map_err(failed)?
    };
}

/// A query's error, or its time limit run out: PostgreSQL's statement_timeout (query_canceled,
/// 57014), MySQL's max_execution_time (ER_QUERY_TIMEOUT, 3024) or MariaDB's max_statement_time
/// (ER_STATEMENT_TIMEOUT, 1969).
fn unanswered(err: sqlx::Error, within: Duration) -> Unanswered {
    if let sqlx::Error::Database(db) = &err {
        let mysql = db.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>().map(|e| e.number());
        if db.code().as_deref() == Some("57014") || matches!(mysql, Some(3024 | 1969)) {
            return Unanswered::TookTooLong(within);
        }
    }
    Unanswered::Failed(failed(err))
}

fn failed(err: sqlx::Error) -> Failure {
    Failure::of(&err)
}

pub(super) async fn check(
    pools: &Pools,
    sql: &str,
    keep: usize,
    check: Check,
    within: Duration,
) -> Result<Outcome, Unanswered> {
    let limit = within.as_millis();
    match pools {
        Pools::Postgres(pool) => {
            let mut conn = pool.acquire().await.map_err(failed)?.detach();
            let result = async {
                exec!(&mut conn, "BEGIN READ ONLY");
                exec!(&mut conn, &format!("SET LOCAL statement_timeout = {limit}"));
                let outcome = collect!(&mut conn, sql, Some(keep), false).map_err(|e| unanswered(e, within));
                exec!(&mut conn, "ROLLBACK");
                outcome
            }
            .await;
            let _ = conn.close().await;
            result
        }
        Pools::Mysql(pool, flavor) => {
            let mut conn = pool.acquire().await.map_err(failed)?.detach();
            let result = async {
                let limit = match flavor {
                    Flavor::Mysql => format!("SET SESSION max_execution_time = {limit}"),
                    // MariaDB's is in seconds, and stops any statement, not only a SELECT.
                    Flavor::Mariadb => {
                        format!("SET SESSION max_statement_time = {}", within.as_secs_f64())
                    }
                };
                exec!(&mut conn, &limit);
                // MySQL refuses even EXPLAIN UPDATE in a read-only
                // transaction. EXPLAIN never runs the statement, so it
                // goes in an ordinary one, rolled back all the same.
                let begin = match check {
                    Check::Explain => "START TRANSACTION",
                    Check::Count => "START TRANSACTION READ ONLY",
                };
                exec!(&mut conn, begin);
                let outcome = collect!(&mut conn, sql, Some(keep), true).map_err(|e| unanswered(e, within));
                exec!(&mut conn, "ROLLBACK");
                outcome
            }
            .await;
            let _ = conn.close().await;
            result
        }
        Pools::Sqlite(pool) => {
            let mut conn = pool.acquire().await.map_err(failed)?.detach();
            let result = async {
                exec!(&mut conn, "PRAGMA query_only = ON");
                exec!(&mut conn, "BEGIN");
                let outcome = collect!(&mut conn, sql, Some(keep), false).map_err(|e| unanswered(e, within));
                exec!(&mut conn, "ROLLBACK");
                outcome
            }
            .await;
            let _ = conn.close().await;
            result
        }
    }
}
