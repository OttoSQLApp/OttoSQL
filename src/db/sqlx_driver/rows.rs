//! What sqlx's rows hold, as text: each value as its server prints it, and a
//! statement's rows as they stream in.

use sqlx::mysql::{MySql, MySqlRow};
use sqlx::postgres::PgRow;
use sqlx::sqlite::SqliteRow;
use sqlx::{Row as _, TypeInfo as _, ValueRef as _};

use crate::db::browse::{CELL_CHARS, Dialect};
use crate::db::bytes::hex;
use crate::db::query::{MOST_RESULTS, Outcome};
use crate::db::stored::{Stored, Whole};

/// A statement's results as they stream in. The server ends each before the next starts,
/// and MySQL ends a CALL once more, after its last.
#[derive(Default)]
pub(super) struct Results {
    ended: Vec<Outcome>,
    now: Outcome,
    affected: u64,
    left_out: u64,
    /// The last end had no rows before it: a result with none, or the statement's own end.
    bare_end: bool,
}

impl Results {
    /// Another row of the result coming in: where to put it, and whether it's kept.
    pub(super) fn row(&mut self, keep: Option<usize>) -> (&mut Outcome, bool) {
        self.a_result_with_none();
        self.now.total += 1;
        // Everything is read (the server sends it anyway); only the first rows are kept.
        let kept = self.ended.len() < MOST_RESULTS && keep.is_none_or(|keep| self.now.rows.len() < keep);
        (&mut self.now, kept)
    }

    pub(super) fn end(&mut self, affected: u64) {
        self.a_result_with_none();
        self.affected += affected;
        if self.now.total > 0 {
            let ended = std::mem::take(&mut self.now);
            self.keep(ended);
        } else {
            self.bare_end = affected == 0;
        }
    }

    /// More came after an end with no rows, so that was a result.
    fn a_result_with_none(&mut self) {
        if std::mem::take(&mut self.bare_end) {
            self.keep(Outcome { no_rows: true, ..Outcome::default() });
        }
    }

    fn keep(&mut self, result: Outcome) {
        if self.ended.len() < MOST_RESULTS {
            self.ended.push(result);
        } else {
            self.left_out += 1;
        }
    }

    pub(super) fn outcome(mut self) -> Outcome {
        // Rows with no end after them are a result all the same.
        if self.now.total > 0 {
            self.end(0);
        }
        let mut ended = self.ended.into_iter();
        let first = ended.next().unwrap_or_default();
        Outcome { affected: self.affected, more: ended.collect(), left_out: self.left_out, ..first }
    }
}

/// Streams a statement's results into an [`Outcome`]. A macro, because the
/// three connection types share no trait that streams generically.
macro_rules! collect {
    ($executor:expr, $sql:expr, $keep:expr, $mysql:expr) => {{
        let mut results = $crate::db::sqlx_driver::rows::Results::default();
        let mut stream = sqlx::raw_sql(AssertSqlSafe($sql.to_owned())).fetch_many($executor);
        let mut result = Ok(());
        loop {
            match stream.try_next().await {
                Ok(Some(Either::Left(done))) => results.end(done.rows_affected()),
                Ok(Some(Either::Right(row))) => {
                    let (outcome, kept) = results.row($keep);
                    if outcome.columns.is_empty() {
                        outcome.columns = row.columns().iter().map(|c| c.name().to_owned()).collect();
                        outcome.types = $crate::db::sqlx_driver::rows::types(row.columns());
                    }
                    if kept {
                        outcome.rows.push((0..row.len()).map(|i| cell(&row, i, $mysql)).collect());
                        outcome.stored.extend($crate::db::sqlx_driver::rows::SaysStored::stored(&row));
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        result.map(|()| results.outcome())
    }};
}
pub(super) use collect;

/// A column's type by the name it's shown and read by.
pub(super) trait Shown {
    fn shown(&self) -> String;
}

impl Shown for sqlx::mysql::MySqlTypeInfo {
    /// MySQL marks text with a `_bin` collation binary, as it does MariaDB's
    /// json, uuid and inet; only the binary character set is.
    fn shown(&self) -> String {
        let name = self.name();
        if <String as sqlx::Type<MySql>>::compatible(self) {
            name.replace("BINARY", "CHAR").replace("BLOB", "TEXT")
        } else {
            name.to_owned()
        }
    }
}

impl Shown for sqlx::postgres::PgTypeInfo {
    fn shown(&self) -> String {
        self.name().to_owned()
    }
}

impl Shown for sqlx::sqlite::SqliteTypeInfo {
    fn shown(&self) -> String {
        self.name().to_owned()
    }
}

/// The columns' types, as [`Shown`].
pub(super) fn types<C: sqlx::Column>(columns: &[C]) -> Vec<String>
where
    <C::Database as sqlx::Database>::TypeInfo: Shown,
{
    columns.iter().map(|c| c.type_info().shown()).collect()
}

/// One value as display text: NULL stays `None`, binary shows as the grid's (`0xAB` on MySQL,
/// `X'AB'` on SQLite), and long text is cut like the grid's.
pub(super) fn cell<R>(row: &R, i: usize, mysql: bool) -> Option<Box<str>>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    for<'r> String: sqlx::Decode<'r, R::Database>,
    for<'r> Vec<u8>: sqlx::Decode<'r, R::Database>,
    <R::Database as sqlx::Database>::TypeInfo: Shown,
{
    let cut: String = value(row, i, mysql, Some(CELL_CHARS + 1))?.chars().take(CELL_CHARS + 1).collect();
    Some(cut.into_boxed_str())
}

/// What each of a row's values is, where its columns don't say: on SQLite.
pub(super) trait SaysStored {
    fn stored(&self) -> Option<Box<[Option<Stored>]>> {
        None
    }
}

impl SaysStored for PgRow {}

impl SaysStored for MySqlRow {}

impl SaysStored for SqliteRow {
    fn stored(&self) -> Option<Box<[Option<Stored>]>> {
        Some((0..self.len()).map(|i| stored(self, i)).collect())
    }
}

/// What a value of SQLite's is; `None` for NULL.
fn stored(row: &SqliteRow, i: usize) -> Option<Stored> {
    let raw = row.try_get_raw(i).ok().filter(|raw| !raw.is_null())?;
    match raw.type_info().name() {
        "INTEGER" => row.try_get_unchecked(i).ok().map(Stored::Integer),
        "REAL" => row.try_get_unchecked(i).ok().map(Stored::Real),
        "TEXT" if row.try_get_unchecked::<&str, _>(i).is_err() => Some(Stored::Garbled),
        "TEXT" => Some(Stored::Text),
        "BLOB" => Some(Stored::Bytes),
        _ => None,
    }
}

/// One of SQLite's values whole, for export: its text, and what it is.
pub(super) fn whole_stored(row: &SqliteRow, i: usize) -> Option<Whole> {
    Some(Whole { text: value(row, i, false, None)?, stored: stored(row, i) })
}

/// One value whole, for export: binary as hex (`0x…`) on every database.
pub(super) fn whole<R>(row: &R, i: usize, mysql: bool) -> Option<String>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    for<'r> String: sqlx::Decode<'r, R::Database>,
    for<'r> Vec<u8>: sqlx::Decode<'r, R::Database>,
    <R::Database as sqlx::Database>::TypeInfo: Shown,
{
    value(row, i, mysql, None)
}

/// A value as text: with a `cut`, as a cell shows it, and only that much is needed; without,
/// as a file has it.
fn value<R>(row: &R, i: usize, mysql: bool, cut: Option<usize>) -> Option<String>
where
    R: sqlx::Row,
    usize: sqlx::ColumnIndex<R>,
    for<'r> String: sqlx::Decode<'r, R::Database>,
    for<'r> Vec<u8>: sqlx::Decode<'r, R::Database>,
    <R::Database as sqlx::Database>::TypeInfo: Shown,
{
    let raw = row.try_get_raw(i).ok()?;
    if raw.is_null() {
        return None;
    }
    let type_name = raw.type_info().shown().to_ascii_uppercase();
    let binary = type_name.contains("BLOB") || type_name.contains("BINARY") || (mysql && type_name == "BIT");
    let text = if binary {
        None
    } else {
        // The value arrives as text, so it decodes as a string whatever its type.
        row.try_get_unchecked::<String, _>(i).ok()
    };
    Some(text.unwrap_or_else(|| {
        let bytes = row.try_get_unchecked::<Vec<u8>, _>(i).unwrap_or_default();
        let take = cut.map_or(bytes.len(), |n| n / 2 + 1);
        let hex = hex(&bytes[..take.min(bytes.len())]);
        if cut.is_some() && !mysql { Dialect::Sqlite.shown_bytes(&hex) } else { format!("0x{hex}") }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What's collected of `came`: a row for `None`, an end with so many rows changed for `Some`.
    /// Each result as the rows it had.
    fn collected(came: &[Option<u64>]) -> (Vec<u64>, u64) {
        let mut results = Results::default();
        for one in came {
            match one {
                None => _ = results.row(None),
                Some(affected) => results.end(*affected),
            }
        }
        let first = results.outcome();
        let affected = first.affected;
        let nothing = first.total == 0 && !first.no_rows;
        let all = std::iter::once(first.clone()).chain(first.more);
        (if nothing { Vec::new() } else { all.map(|one| one.total).collect() }, affected)
    }

    #[test]
    fn a_statement_s_results_are_told_apart_by_their_ends() {
        let (row, end) = (None, Some(0));
        // A SELECT, one with no rows, and an UPDATE: one end each.
        assert_eq!(collected(&[row, row, end]), (vec![2], 0));
        assert_eq!(collected(&[end]), (vec![], 0));
        assert_eq!(collected(&[Some(3)]), (vec![], 3));
        // A CALL's own end comes after its results', and isn't one.
        assert_eq!(collected(&[row, end, end]), (vec![1], 0));
        assert_eq!(collected(&[row, end, end, row, row, end, Some(5)]), (vec![1, 0, 2], 5));
        assert_eq!(collected(&[end, end]), (vec![0], 0));
        // Rows changed on the way aren't a result with no rows.
        assert_eq!(collected(&[Some(2), row, end]), (vec![1], 2));
        // No row is lost for want of an end.
        assert_eq!(collected(&[row, end, row]), (vec![1, 1], 0));
        assert_eq!(collected(&[row]), (vec![1], 0));
    }
}
