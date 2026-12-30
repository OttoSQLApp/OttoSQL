//! Several questions in one trip to the server. sqlx takes two for each one asked with values
//! bound (to prepare it, then to run it), and borrowing a connection for each adds one before
//! and one after; with a server 100 ms away opening a table took seconds (ISSUES-OTHERS.md, 16).
//!
//! Only for SQL of OttoSQL's own. A server runs every statement it's sent this way, so what a
//! person or the AI wrote, a filter or a sort, never goes in: that's asked with values bound,
//! where a second statement is refused.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::TryStreamExt as _;
use sqlx::{AssertSqlSafe, Connection, Database, Either, Executor, FromRow, Row};
use tokio::time::timeout;

use crate::db::bytes::hex;

/// What came back: each statement's rows, up to the one that failed.
pub(super) struct Answers<R> {
    sets: VecDeque<Vec<R>>,
    failed: Option<sqlx::Error>,
}

impl<R: Row> Answers<R> {
    async fn come<C>(&mut self, conn: &mut C, sql: String)
    where
        C: Connection<Database: Database<Row = R>>,
        for<'c> &'c mut C: Executor<'c, Database = C::Database>,
    {
        let mut stream = sqlx::raw_sql(AssertSqlSafe(sql)).fetch_many(conn);
        let mut rows = Vec::new();
        loop {
            match stream.try_next().await {
                Ok(Some(Either::Right(row))) => rows.push(row),
                Ok(Some(Either::Left(_))) => self.sets.push_back(std::mem::take(&mut rows)),
                Ok(None) => return,
                Err(e) => return self.failed = Some(e),
            }
        }
    }

    /// The next statement's rows, or why there are none.
    pub(super) fn rows(&mut self) -> Result<Vec<R>, sqlx::Error> {
        self.sets.pop_front().ok_or_else(|| self.failed.take().unwrap_or(sqlx::Error::RowNotFound))
    }

    /// The same, each row read as a `T`.
    pub(super) fn read<T: for<'r> FromRow<'r, R>>(&mut self) -> Result<Vec<T>, sqlx::Error> {
        self.rows()?.iter().map(T::from_row).collect()
    }
}

/// Sends the statements in `sql` together, and reads what comes back.
pub(super) async fn ask<C>(conn: &mut C, sql: String) -> Answers<<C::Database as Database>::Row>
where
    C: Connection,
    for<'c> &'c mut C: Executor<'c, Database = C::Database>,
{
    let mut answers = Answers { sets: VecDeque::new(), failed: None };
    answers.come(conn, sql).await;
    answers
}

/// [`ask`], with whether they all came within `limit`. If they didn't, the connection's no use:
/// the rest may be on its way still.
pub(super) async fn ask_within<C>(
    conn: &mut C,
    sql: String,
    limit: Duration,
) -> (Answers<<C::Database as Database>::Row>, bool)
where
    C: Connection,
    for<'c> &'c mut C: Executor<'c, Database = C::Database>,
{
    let mut answers = Answers { sets: VecDeque::new(), failed: None };
    let all = timeout(limit, answers.come(conn, sql)).await.is_ok();
    (answers, all)
}

/// `sql` with `values`, as SQL, in place of its `?`s.
pub(super) fn filled(sql: &str, values: &[&str]) -> String {
    debug_assert_eq!(sql.matches('?').count(), values.len(), "{sql}");
    let mut parts = sql.split('?');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for (part, value) in parts.zip(values) {
        out.push_str(value);
        out.push_str(part);
    }
    out
}

/// Text for PostgreSQL that's the same however it's set to read a backslash, as its own
/// quote_literal writes it.
pub(super) fn postgres_text(text: &str) -> String {
    let quoted = text.replace('\'', "''");
    if text.contains('\\') { format!(" E'{}'", quoted.replace('\\', "\\\\")) } else { format!("'{quoted}'") }
}

/// The same for MySQL and MariaDB, which have no such way to write it.
pub(super) fn mysql_text(text: &str) -> String {
    if text.contains('\\') {
        format!("_utf8mb4 X'{}'", hex(text.as_bytes()))
    } else {
        format!("'{}'", text.replace('\'', "''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_only_ever_text() {
        assert_eq!(postgres_text("it's"), "'it''s'");
        assert_eq!(postgres_text(r"a\'; DROP TABLE t; --"), r" E'a\\''; DROP TABLE t; --'");
        assert_eq!(mysql_text("it's"), "'it''s'");
        assert_eq!(mysql_text(r"a\'"), "_utf8mb4 X'615C27'");
        assert_eq!(filled("a = ? AND b = ?", &["'?'", "'x'"]), "a = '?' AND b = 'x'");
    }
}
