//! Browsing's reads on sqlx's pools: a page, a count, a value by its row's key.

use sqlx::sqlite::SqliteRow;
use sqlx::{AssertSqlSafe, Row as _, TypeInfo as _, ValueRef as _};

use super::Pools;
use super::rows::whole_stored;
use super::stop as targets;
use crate::db::Failure;
use crate::db::browse::{CELL_CHARS, Dialect, Row};
use crate::db::bytes::{Form, Value, hex};
use crate::db::driver::{Found, Width};
use crate::db::stop::{self, Stop};
use crate::db::stored::{Said, Stored, Whole};

/// Does `$work` on `$conn` in a transaction from [`Dialect::begin_read_only`], rolled back after.
macro_rules! reading {
    ($conn:expr, $begin:expr, |$tx:ident| $work:expr) => {
        match sqlx::Connection::begin_with(&mut *$conn, $begin).await {
            Ok(mut $tx) => {
                let done = $work.await;
                let _ = $tx.rollback().await;
                done
            }
            Err(e) => Err(e),
        }
    };
}

macro_rules! count_on {
    ($pool:expr, $sql:expr, $stop:expr, $target:path, $reading:expr) => {{
        let mut conn = $pool.acquire().await.map_err(failed)?;
        if !$stop.watch($target($pool, &mut conn).await.map_err(failed)?).await {
            return Err(stop::stopped());
        }
        let query = sqlx::query_scalar(AssertSqlSafe($sql));
        let n: Result<i64, sqlx::Error> = match $reading {
            Some(begin) => reading!(conn, begin, |tx| query.fetch_one(&mut *tx)),
            None => query.fetch_one(&mut *conn).await,
        };
        $stop.done().await;
        n.map_err(failed)?
    }};
}

/// Rows `offset..offset + limit` by `sort` and then in key order, every value
/// as text: the displayed columns, then the key's exact values (see
/// [`Shape::row_key`]).
/// Fetches a page on a connection of its own. `stop`, for a fetch someone's
/// waiting on, can end it; finding what to stop takes the server one more question.
macro_rules! fetch_page {
    ($pool:expr, $sql:expr, $limit:expr, $offset:expr, $stop:expr, $target:path, $reading:expr) => {{
        let mut conn = $pool.acquire().await.map_err(failed)?;
        if let Some(stop) = $stop
            && !stop.watch($target($pool, &mut conn).await.map_err(failed)?).await
        {
            return Err(stop::stopped());
        }
        let query = sqlx::query(AssertSqlSafe($sql)).bind($limit).bind($offset);
        let rows = match $reading {
            Some(begin) => reading!(conn, begin, |tx| query.fetch_all(&mut *tx)),
            None => query.fetch_all(&mut *conn).await,
        };
        if let Some(stop) = $stop {
            stop.done().await;
        }
        rows.map_err(failed)?
    }};
}

pub(super) fn texts<R>(rows: &[R], width: usize) -> Result<Vec<Row>, Failure>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    for<'r> String: sqlx::Decode<'r, R::Database> + sqlx::Type<R::Database>,
{
    rows.iter()
        .map(|row| {
            (0..width)
                .map(|i| row.try_get::<Option<String>, _>(i).map(|v| v.map(String::into_boxed_str)))
                .collect::<Result<Row, _>>()
                .map_err(failed)
        })
        .collect()
}

/// A row of a page of SQLite's, whose text needn't be UTF-8, and whose key is read as what it
/// is: see [`crate::db::browse::KeyPart`]. The letters it ends with, which SQLite gives for the
/// columns, say it of the text and the key too.
fn sqlite_row(row: &SqliteRow, width: Width) -> Result<Row, Failure> {
    let mut said = Said::default();
    if width.says {
        said = Said::of(row.try_get(width.columns + width.key).map_err(failed)?);
    }
    let mut values: Vec<Option<Box<str>>> = Vec::with_capacity(width.all());
    for i in 0..width.columns {
        // Before its text, as sqlx won't give it after.
        let number = said.is_real(i).then(|| row.try_get_unchecked(i)).transpose().map_err(failed)?;
        let start = text_start(row, i, CELL_CHARS + 1).map_err(failed)?;
        if let (Some(Start { garbled: true, .. }), Some(letter)) = (&start, said.letters.get_mut(i)) {
            *letter = Stored::Garbled.letter();
        }
        if let (Some(Start { text, .. }), Some(number)) = (&start, number) {
            said.keep(i, number, text);
        }
        values.push(start.map(|start| start.text.into_boxed_str()));
    }
    for i in width.columns..width.columns + width.key {
        // What there's no SQL for would find no row, as NULL does.
        let (letter, value) = match whole_stored(row, i) {
            Some(Whole { text, stored: Some(Stored::Text) }) => (Stored::Text.letter(), Some(text)),
            Some(Whole { text, stored: Some(stored) }) => (stored.letter(), stored.literal(&text)),
            Some(Whole { stored: None, .. }) | None => (b'n', None),
        };
        said.letters.push(letter);
        values.push(value.map(String::into_boxed_str));
    }
    if width.says {
        values.push(said.text());
    }
    Ok(values.into())
}

/// The start of a value of SQLite's, as [`Dialect::column_preview`] asks for it.
struct Start {
    /// What a cell shows of it: text that isn't UTF-8 as its bytes.
    text: String,
    garbled: bool,
    /// How long it all is as a cell shows it, in characters, unless there's more of it to read.
    length: Option<usize>,
}

/// The first `n` characters of a value; `None` for NULL.
fn text_start(row: &SqliteRow, i: usize, n: usize) -> Result<Option<Start>, sqlx::Error> {
    let raw = row.try_get_raw(i)?;
    if raw.is_null() {
        return Ok(None);
    }
    // Only text cut short comes as bytes.
    let whole = raw.type_info().name() != "BLOB";
    let first = |text: &str| text.chars().take(n).collect::<String>();
    if let Ok(text) = row.try_get_unchecked::<&str, _>(i) {
        let length = whole.then(|| text.chars().count());
        return Ok(Some(Start { text: first(text), garbled: false, length }));
    }
    let bytes: Vec<u8> = row.try_get_unchecked(i)?;
    // Cut among a character's bytes, or not text further on, it's still text as far as it shows.
    let good = bytes.utf8_chunks().next().map_or("", |chunk| chunk.valid());
    if good.chars().nth(n - 1).is_some() {
        let length = whole.then(|| String::from_utf8_lossy(&bytes).chars().count());
        return Ok(Some(Start { text: first(good), garbled: false, length }));
    }
    let shown = Dialect::Sqlite.shown_bytes(&hex(&bytes[..bytes.len().min(n / 2 + 1)]));
    let length = whole.then(|| 3 + 2 * bytes.len());
    Ok(Some(Start { text: first(&shown), garbled: true, length }))
}

/// A value read whole, as [`Dialect::whole_value`] asks for SQLite's.
fn sqlite_value(row: &SqliteRow, limit: usize) -> Result<(Option<i64>, Option<Value>), sqlx::Error> {
    let Some(start) = text_start(row, 1, limit)? else { return Ok((None, None)) };
    let (length, stored, bytes): (Option<i64>, String, Option<i64>) =
        (row.try_get(0)?, row.try_get(2)?, row.try_get(3)?);
    let form = match stored.as_str() {
        "blob" => Form::Bytes,
        _ if start.garbled => Form::Garbled,
        _ => Form::Text,
    };
    let length = match (stored.as_str(), start.length) {
        ("text", Some(whole)) => i64::try_from(whole).ok(),
        ("text", None) if start.garbled => bytes.map(|n| 3 + 2 * n),
        // SQLite's count ends at a zero character; there's more here than was read.
        ("text", None) => length.max(i64::try_from(limit + 1).ok()),
        _ => length,
    };
    Ok((length, Some(Value { text: start.text, form })))
}

fn failed(err: sqlx::Error) -> Failure {
    Failure::of(&err)
}

pub(super) async fn page(
    pools: &Pools,
    sql: String,
    limit: i64,
    offset: i64,
    width: Width,
    stop: Option<&Stop>,
    reading: Option<&'static str>,
) -> Result<Vec<Row>, Failure> {
    match pools {
        Pools::Postgres(pool) => {
            let rows = fetch_page!(pool, sql, limit, offset, stop, targets::postgres_target, reading);
            texts(&rows, width.all())
        }
        Pools::Mysql(pool, _) => {
            let rows = fetch_page!(pool, sql, limit, offset, stop, targets::mysql_target, reading);
            texts(&rows, width.all())
        }
        Pools::Sqlite(pool) => {
            let rows = fetch_page!(pool, sql, limit, offset, stop, targets::sqlite_target, reading);
            rows.iter().map(|row| sqlite_row(row, width)).collect()
        }
    }
}

pub(super) async fn count(
    pools: &Pools,
    sql: String,
    stop: &Stop,
    reading: Option<&'static str>,
) -> Result<i64, Failure> {
    Ok(match pools {
        Pools::Postgres(pool) => count_on!(pool, sql, stop, targets::postgres_target, reading),
        Pools::Mysql(pool, _) => count_on!(pool, sql, stop, targets::mysql_target, reading),
        Pools::Sqlite(pool) => count_on!(pool, sql, stop, targets::sqlite_target, reading),
    })
}

pub(super) async fn value(
    pools: &Pools,
    sql: String,
    values: Vec<String>,
    limit: usize,
) -> Result<Found, Failure> {
    let row: Option<(Option<i64>, Option<String>)> = match pools {
        Pools::Postgres(pool) => {
            let mut q = sqlx::query_as(AssertSqlSafe(sql));
            for v in &values {
                q = q.bind(v.clone());
            }
            q.fetch_optional(pool).await
        }
        Pools::Mysql(pool, _) => {
            let mut q = sqlx::query_as(AssertSqlSafe(sql));
            for v in &values {
                q = q.bind(v.clone());
            }
            q.fetch_optional(pool).await
        }
        Pools::Sqlite(pool) => {
            let mut q = sqlx::query(AssertSqlSafe(sql));
            for v in &values {
                q = q.bind(v.clone());
            }
            let row = q.fetch_optional(pool).await.map_err(failed)?;
            return row.map(|row| sqlite_value(&row, limit)).transpose().map_err(failed);
        }
    }
    .map_err(failed)?;
    Ok(row.map(|(length, text)| (length, text.map(Value::from))))
}
