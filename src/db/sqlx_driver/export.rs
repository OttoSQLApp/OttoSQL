//! Export's reads on sqlx's pools: a table's or a query's rows, streamed.

use futures_util::TryStreamExt;
use sqlx::mysql::MySqlRow;
use sqlx::postgres::PgRow;
use sqlx::{AssertSqlSafe, Connection as _, Row as _};

use super::Pools;
use super::rows::{whole, whole_stored};
use super::stop as targets;
use crate::db::Failure;
use crate::db::driver::Each;
use crate::db::stop::{self, Stop};
use crate::db::stored::Whole;

/// Hands each row `$rows` streams to `$each`, its values read by `$values`.
macro_rules! each_row {
    ($rows:expr, $stop:expr, $each:expr, |$row:ident| $values:expr) => {{
        let mut rows = $rows;
        let mut read = 0u64;
        while let Some($row) = rows.try_next().await.map_err(failed)? {
            if $stop.was_asked() {
                return Err(stop::stopped());
            }
            $each($values)?;
            read += 1;
        }
        Ok(read)
    }};
}

/// Streams `$sql` on a connection of its own, which is closed after, so
/// nothing left on it goes back to the pool. `$raw` runs it as written (a
/// query's own SQL, whose values come as their own types, each read by `$whole`);
/// otherwise every column is text already.
macro_rules! stream {
    ($pool:expr, $sql:expr, $raw:expr, $begin:expr, $whole:expr, $stop:expr, $target:path, $each:expr) => {{
        let mut conn = $pool.acquire().await.map_err(failed)?.detach();
        let result = async {
            if !$stop.watch($target($pool, &mut conn).await.map_err(failed)?).await {
                return Err(stop::stopped());
            }
            sqlx::raw_sql($begin).execute(&mut conn).await.map_err(failed)?;
            let sql = AssertSqlSafe($sql.clone());
            if $raw {
                each_row!(sqlx::raw_sql(sql).fetch(&mut conn), $stop, $each, |row| {
                    (0..row.len()).map(|i| $whole(&row, i)).collect()
                })
            } else {
                each_row!(sqlx::query(sql).fetch(&mut conn), $stop, $each, |row| {
                    (0..row.len())
                        .map(|i| Ok(row.try_get::<Option<String>, _>(i)?.map(Whole::from)))
                        .collect::<Result<_, sqlx::Error>>()
                        .map_err(failed)?
                })
            }
        }
        .await;
        let asked = $stop.was_asked();
        $stop.done().await;
        let _ = conn.close().await;
        match result {
            Err(_) if asked => Err(stop::stopped()),
            result => result,
        }
    }};
}

fn failed(err: sqlx::Error) -> Failure {
    Failure::of(&err)
}

pub(super) async fn stream(
    pools: &Pools,
    begin: &'static str,
    sql: String,
    raw: bool,
    stop: &Stop,
    each: Each<'_>,
) -> Result<u64, Failure> {
    match pools {
        Pools::Postgres(pool) => {
            let whole = |row: &PgRow, i| whole(row, i, false).map(Whole::from);
            stream!(pool, sql, raw, begin, whole, stop, targets::postgres_target, each)
        }
        Pools::Mysql(pool, _) => {
            let whole = |row: &MySqlRow, i| whole(row, i, true).map(Whole::from);
            stream!(pool, sql, raw, begin, whole, stop, targets::mysql_target, each)
        }
        // A table's come as their own types too, as its columns don't say them.
        Pools::Sqlite(pool) => {
            stream!(pool, sql, true, begin, whole_stored, stop, targets::sqlite_target, each)
        }
    }
}
