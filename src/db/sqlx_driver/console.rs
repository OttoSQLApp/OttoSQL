//! A query tab's own connection, by way of sqlx: made as the pool makes its own,
//! never one of the pool's, and what the server says of a run that fails.

use std::sync::Arc;

use futures_util::TryStreamExt;
use futures_util::future::BoxFuture;
use sqlx::mysql::{MySqlConnection, MySqlDatabaseError};
use sqlx::postgres::{PgConnection, PgDatabaseError, PgErrorPosition};
use sqlx::sqlite::SqliteConnection;
use sqlx::{AssertSqlSafe, Column as _, Connection as _, Either, Row as _};

use super::Pools;
use super::rows::{cell, collect};
use super::stop;
use crate::db::driver::{Connection, Leads, Target};
use crate::db::query::{Outcome, QueryError};
use crate::db::{Failure, UNREACHED, connection_failed};

pub(super) struct SqlxConsole {
    connection: Conn,
    target: Arc<dyn Target>,
}

enum Conn {
    Postgres(PgConnection),
    Mysql(MySqlConnection),
    Sqlite(SqliteConnection),
}

/// One straight try at a connection with the pool's settings, within its time
/// limit. The pool takes a refused connection for a server starting up and
/// tries again until its time limit runs out (sqlx's `PoolInner::connect`); a
/// server that's down says so to this at once (found 2026-12-18, a real one
/// stopped: 10 to 30 s before the toolbar said so).
pub(super) async fn try_once<DB: sqlx::Database>(
    pool: &sqlx::Pool<DB>,
) -> Result<DB::Connection, sqlx::Error> {
    use sqlx::ConnectOptions as _;
    let options = pool.connect_options();
    let limit = pool.options().get_acquire_timeout();
    tokio::time::timeout(limit, options.connect()).await.unwrap_or(Err(sqlx::Error::PoolTimedOut))
}

/// A new connection, made as the pool makes its own, through a pool of one
/// with its settings: its time limit, and the checks it runs on each it opens,
/// such as a read-only session's guard (AI-11), which a connection opened
/// straight from its settings would skip on MySQL and MariaDB (found
/// 2026-12-18, before it merged). Never one of the pool's, which may have gone
/// stale.
async fn fresh<DB: sqlx::Database>(pool: &sqlx::Pool<DB>) -> Result<DB::Connection, sqlx::Error> {
    // A server that's down says so at once to one straight try, where the pool
    // would keep trying until its time limit.
    let _ = try_once(pool).await?.close().await;
    let own = pool.options().clone().max_connections(1).connect_lazy_with((*pool.connect_options()).clone());
    let conn = own.acquire().await?.detach();
    own.close().await;
    Ok(conn)
}

/// Opens one, knowing what to stop on it.
pub(super) async fn open(pools: &Pools) -> Result<Box<dyn Connection>, Failure> {
    let taken = async {
        let (connection, target) = match pools {
            Pools::Postgres(pool) => {
                let mut conn = fresh(pool).await?;
                let target = stop::postgres_target(pool, &mut conn).await?;
                (Conn::Postgres(conn), target)
            }
            Pools::Mysql(pool, _) => {
                let mut conn = fresh(pool).await?;
                let target = stop::mysql_target(pool, &mut conn).await?;
                (Conn::Mysql(conn), target)
            }
            Pools::Sqlite(pool) => {
                let mut conn = fresh(pool).await?;
                let target = stop::sqlite_target(pool, &mut conn).await?;
                (Conn::Sqlite(conn), target)
            }
        };
        Ok::<_, sqlx::Error>(Box::new(SqlxConsole { connection, target }) as Box<dyn Connection>)
    }
    .await;
    taken.map_err(|e| {
        // Out of reach, it says so plainly; the toolbar says when it's back (CONN-15).
        if connection_failed(&e) {
            Failure::new(UNREACHED, format!("{e}. Run it again once the connection's back.")).broken_by(&e)
        } else {
            Failure::new(e.to_string(), "Couldn't get a connection to run queries on.")
        }
    })
}

impl Connection for SqlxConsole {
    fn run<'a>(
        &'a mut self,
        sql: &'a str,
        keep: Option<usize>,
    ) -> BoxFuture<'a, Result<Outcome, QueryError>> {
        Box::pin(async move {
            let result = match &mut self.connection {
                Conn::Postgres(conn) => collect!(&mut *conn, sql, keep, false),
                Conn::Mysql(conn) => collect!(&mut *conn, sql, keep, true),
                Conn::Sqlite(conn) => collect!(&mut *conn, sql, keep, false),
            };
            result.map_err(|e| query_error(e, sql))
        })
    }

    fn answers(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let ping = match &mut self.connection {
                Conn::Postgres(conn) => conn.ping().await,
                Conn::Mysql(conn) => conn.ping().await,
                Conn::Sqlite(conn) => conn.ping().await,
            };
            ping.is_ok()
        })
    }

    fn follow_schema<'a>(&'a mut self, schema: Option<&'a str>) -> BoxFuture<'a, Result<(), Failure>> {
        Box::pin(async move {
            let Conn::Postgres(conn) = &mut self.connection else { return Ok(()) };
            let set = async {
                sqlx::query("RESET search_path").execute(&mut *conn).await?;
                if let Some(schema) = schema {
                    sqlx::query(
                        "SELECT set_config('search_path', format('%I, %s', $1::text, current_setting('search_path')), false)
                         WHERE current_schema() IS DISTINCT FROM $1::text",
                    )
                    .bind(schema)
                    .execute(&mut *conn)
                    .await?;
                }
                Ok::<_, sqlx::Error>(())
            };
            set.await
                .map_err(|e| Failure::new(e.to_string(), "Couldn't switch the query connection's schema."))?;
            Ok(())
        })
    }

    /// Its temporary tables and its own catalog, which it always looks in, aren't a schema to be in.
    fn leads_to(&mut self) -> BoxFuture<'_, Result<Leads, Failure>> {
        Box::pin(async move {
            let Conn::Postgres(conn) = &mut self.connection else { return Ok(Leads::Elsewhere) };
            let first: Option<String> = sqlx::query_scalar(
                "SELECT s::text FROM unnest(current_schemas(false)) WITH ORDINALITY AS path (s, n)
                 WHERE s::text !~ '^pg_(catalog$|temp_)' ORDER BY n LIMIT 1",
            )
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| Failure::of(&e))?;
            Ok(first.map_or(Leads::Nowhere, Leads::Schema))
        })
    }

    fn target(&self) -> Arc<dyn Target> {
        self.target.clone()
    }
}

/// The server's message, and where it points: PostgreSQL gives a character
/// position, MySQL a line ("at line 2"), SQLite the token (`near "selec"`).
fn query_error(err: sqlx::Error, sql: &str) -> QueryError {
    let broken = connection_failed(&err);
    let sqlx::Error::Database(db) = &err else {
        return QueryError::plain(Failure::of(&err));
    };
    let message = db.message().to_owned();
    let position = if let Some(pg) = db.try_downcast_ref::<PgDatabaseError>() {
        match pg.position() {
            // 1-based, counted in characters.
            Some(PgErrorPosition::Original(n)) => sql.char_indices().nth(n.saturating_sub(1)).map(|(b, _)| b),
            _ => None,
        }
    } else if db.try_downcast_ref::<MySqlDatabaseError>().is_some() {
        mysql_line(&message).and_then(|line| line_start(sql, line))
    } else {
        sqlite_near(&message).and_then(|token| sql.find(&token))
    };
    let hint = match db.code().as_deref() {
        Some("42P01") | Some("42S02") => Some("Check the table name and the schema it's in.".to_owned()),
        Some("42703") | Some("42S22") => Some("Check the column name.".to_owned()),
        _ => None,
    };
    let fixable = if let Some(my) = db.try_downcast_ref::<MySqlDatabaseError>() {
        // MySQL files "access denied" under 42000 too; its numbers tell them apart.
        const DENIED: [u16; 6] = [1044, 1045, 1142, 1143, 1227, 1370];
        sql_state_fixable(my.code()) && !DENIED.contains(&my.number())
    } else if db.try_downcast_ref::<PgDatabaseError>().is_some() {
        sql_state_fixable(db.code().as_deref())
    } else {
        // SQLite: SQLITE_ERROR, its plain error, covers syntax and unknown names.
        db.code().as_deref() == Some("1")
    };
    QueryError {
        failure: Failure { message, hint, host_key: None, broken },
        position,
        fixable,
        lost: None,
        over: false,
    }
}

/// SQLSTATE classes a change to the SQL can fix: 42 (syntax, unknown or
/// ambiguous names, wrong types), 22 (bad values in the SQL) and 21 (a
/// subquery with too many rows); except 42501, a missing privilege.
fn sql_state_fixable(code: Option<&str>) -> bool {
    code.is_some_and(|c| (c.starts_with("42") && c != "42501") || c.starts_with("22") || c.starts_with("21"))
}

/// "… near 'x' at line 3" -> 3
fn mysql_line(message: &str) -> Option<usize> {
    let rest = &message[message.rfind(" at line ")? + " at line ".len()..];
    rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// `near "selec": syntax error` -> "selec"
fn sqlite_near(message: &str) -> Option<String> {
    let rest = &message[message.find("near \"")? + "near \"".len()..];
    Some(rest[..rest.find('"')?].to_owned())
}

fn line_start(sql: &str, line: usize) -> Option<usize> {
    if line <= 1 {
        return Some(0);
    }
    sql.match_indices('\n').nth(line - 2).map(|(i, _)| i + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_to_the_sql_fixes_some_sqlstates_and_not_others() {
        assert!(sql_state_fixable(Some("42703")) && sql_state_fixable(Some("22P02")));
        assert!(!sql_state_fixable(Some("42501")) && !sql_state_fixable(Some("23505")));
    }

    #[test]
    fn mysql_and_sqlite_positions_are_read_from_messages() {
        assert_eq!(mysql_line("You have an error in your SQL syntax; ... near 'frm t' at line 2"), Some(2));
        assert_eq!(line_start("select 1\nfrm t", 2), Some(9));
        assert_eq!(sqlite_near("near \"selec\": syntax error").as_deref(), Some("selec"));
    }
}
