//! Import's work on sqlx's pools: writing a file's rows, and finding the rows a
//! table already holds.

use std::sync::atomic::{AtomicBool, Ordering};

use sqlx::{AssertSqlSafe, Connection as _, Row as _};

use super::Pools;
use super::rows::whole;
use crate::db::dialect::Dialect;
use crate::db::import::{BATCH, Left, Load, Refused, insert_sql};
use crate::db::{Failure, connection_failed};

/// Runs `$sql`, a statement whose result doesn't matter.
macro_rules! exec {
    ($conn:expr, $sql:expr) => {
        sqlx::raw_sql(AssertSqlSafe(String::from($sql))).execute(&mut *$conn).await.map_err(refused)
    };
}

/// Writes the rows in `$tx`, each INSERT after a savepoint; returns how many
/// went in, or why none did.
macro_rules! write_in {
    ($tx:expr, $d:expr, $load:expr, $stop:expr, $progress:expr) => {{
        let mut done = 0u64;
        for batch in $load.rows.chunks(BATCH) {
            if $stop.load(Ordering::Relaxed) {
                return Err(Refused { stopped: true, ..Refused::plain("Stopped.") });
            }
            exec!($tx, "SAVEPOINT ottosql_import")?;
            let sql = insert_sql($d, $load, batch);
            if let Err(whole_batch) = exec!($tx, sql) {
                exec!($tx, "ROLLBACK TO SAVEPOINT ottosql_import")?;
                for row in batch {
                    if let Err(one) = exec!($tx, insert_sql($d, $load, std::slice::from_ref(row))) {
                        return Err(Refused { row: Some(row.0), ..one });
                    }
                }
                return Err(whole_batch);
            }
            exec!($tx, "RELEASE SAVEPOINT ottosql_import")?;
            done += batch.len() as u64;
            $progress(done);
        }
        done
    }};
}

/// The database's words, with PostgreSQL's detail ("Key (email)=(x) already exists.").
fn refused(err: sqlx::Error) -> Refused {
    let sqlx::Error::Database(db) = &err else { return Refused::plain(err.to_string()) };
    let detail = db.try_downcast_ref::<sqlx::postgres::PgDatabaseError>().and_then(|pg| pg.detail());
    match detail {
        Some(detail) => Refused::plain(format!("{} {detail}", db.message())),
        None => Refused::plain(db.message()),
    }
}

/// What was refused, or, when the connection went before the server answered it, may have been
/// done all the same and left `maybe`.
fn unless_done(err: sqlx::Error, maybe: Left) -> Refused {
    let left = if connection_failed(&err) { maybe } else { Left::Nothing };
    Refused { left, ..refused(err) }
}

/// Runs a lookup built here on a connection of its own that can only read, in
/// a read-only transaction, and returns its rows as text.
macro_rules! lookup_on {
    ($pool:expr, $sql:expr, $begin:expr, $mysql:expr) => {{
        let mut conn = $pool.acquire().await.map_err(failed)?.detach();
        let rows = async {
            sqlx::raw_sql($begin).execute(&mut conn).await?;
            let rows = sqlx::raw_sql(AssertSqlSafe($sql)).fetch_all(&mut conn).await?;
            Ok::<_, sqlx::Error>(
                rows.iter()
                    .map(|row| (0..row.len()).map(|i| whole(row, i, $mysql).unwrap_or_default()).collect())
                    .collect::<Vec<Vec<String>>>(),
            )
        }
        .await;
        let _ = conn.close().await;
        rows.map_err(failed)?
    }};
}

fn failed(err: sqlx::Error) -> Failure {
    Failure::of(&err)
}

pub(super) async fn import(
    pools: &Pools,
    d: Dialect,
    load: &Load,
    stop: &AtomicBool,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<u64, Refused> {
    match pools {
        Pools::Postgres(pool) => {
            let mut tx = pool.begin().await.map_err(refused)?;
            if let Some(create) = &load.create {
                exec!(tx, create.as_str())?;
            }
            let done = write_in!(tx, d, load, stop, progress);
            tx.commit().await.map_err(|e| unless_done(e, Left::MaybeRows))?;
            Ok(done)
        }
        Pools::Sqlite(pool) => {
            let mut tx = pool.begin().await.map_err(refused)?;
            if let Some(create) = &load.create {
                exec!(tx, create.as_str())?;
            }
            let done = write_in!(tx, d, load, stop, progress);
            tx.commit().await.map_err(|e| unless_done(e, Left::MaybeRows))?;
            Ok(done)
        }
        Pools::Mysql(pool, _) => {
            // MySQL commits a CREATE TABLE as it runs it, so it goes first, on its own.
            let mut made = Left::Nothing;
            if let Some(create) = &load.create {
                let mut conn = pool.acquire().await.map_err(refused)?;
                let create = sqlx::raw_sql(AssertSqlSafe(create.clone()));
                create.execute(&mut *conn).await.map_err(|e| unless_done(e, Left::MaybeTable))?;
                made = Left::Table;
            }
            let written = async {
                let mut tx = pool.begin().await.map_err(refused)?;
                let done = write_in!(tx, d, load, stop, progress);
                tx.commit().await.map_err(|e| unless_done(e, Left::MaybeRows))?;
                Ok(done)
            };
            written.await.map_err(|r: Refused| match r.left {
                Left::Nothing => Refused { left: made, ..r },
                _ => r,
            })
        }
    }
}

pub(super) async fn lookup(pools: &Pools, sql: String) -> Result<Vec<Vec<String>>, Failure> {
    Ok(match pools {
        Pools::Postgres(pool) => lookup_on!(pool, sql, "BEGIN READ ONLY", false),
        Pools::Mysql(pool, _) => lookup_on!(pool, sql, "START TRANSACTION READ ONLY", true),
        Pools::Sqlite(pool) => lookup_on!(pool, sql, "BEGIN", false),
    })
}
