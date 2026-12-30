//! Writing a file's rows into a table (proposal 22, WS-13), and the lookups
//! that check them first.
//!
//! The rows go in as one transaction, in INSERTs of up to [`BATCH`] rows, after
//! a new table's CREATE TABLE (in the same transaction, but on MySQL, which
//! commits a CREATE TABLE as it runs it). Each INSERT runs after a savepoint:
//! when the database refuses one, its rows are tried one at a time to find
//! the row it refused, and then nothing is kept. Values go as quoted text,
//! which each database reads as the column's type, as Commit's do, but for
//! bytes written as hex, as an export has them (see [`Takes`]). DuckDB has no
//! savepoints and is slow to read values out of SQL, so its driver goes about
//! it in a way of its own (`duckdb_driver/import.rs`), to the same end. So does
//! ClickHouse's, which has no transactions but keeps all of one INSERT or none of it
//! (`clickhouse_driver/import.rs`).
//!
//! The lookups only read: on a [`ReadOnly`], in a transaction that can only
//! read, from SQL built here out of quoted values.

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

use super::browse::{Dialect, TableRef};
use super::bytes::Takes;
use super::can::Want;
use super::{Failure, ReadOnly, Session};

/// Rows in each INSERT.
pub const BATCH: usize = 500;
/// Values in each lookup. DuckDB reads the whole column for each, whatever it asks, so it's
/// asked for more at once: a million took 16 seconds, not 40 (26 Dec 2026).
const fn lookup(d: Dialect) -> usize {
    match d {
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Clickhouse => 500,
        Dialect::Duckdb => 5000,
    }
}

/// What happens to a row whose key the table holds already.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Conflict {
    /// The database refuses it, and nothing is kept.
    Stop,
    Skip,
    /// The row there takes the file's values.
    Update,
}

/// A column that values from a file go into, or are looked up by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub takes: Takes,
    /// As the database names it. Nothing for one that's only looked up by.
    pub type_name: String,
}

/// One that takes them as text.
impl From<&str> for Column {
    fn from(name: &str) -> Self {
        Column { name: name.to_owned(), takes: Takes::Text, type_name: String::new() }
    }
}

/// What to write.
#[derive(Clone, Debug)]
pub struct Load {
    pub table: TableRef,
    /// A new table's CREATE TABLE, run first.
    pub create: Option<String>,
    pub columns: Vec<Column>,
    /// The columns a row already there is found by, for Skip and Update.
    pub key: Vec<String>,
    pub conflict: Conflict,
    /// Each row's number in the file, and its values in `columns`' order.
    pub rows: Vec<(u64, Vec<Option<String>>)>,
}

/// Why nothing was written, or nobody knows whether it was.
#[derive(Clone, Debug, PartialEq)]
pub struct Refused {
    /// The file's row the database refused, when it was one row.
    pub row: Option<u64>,
    pub message: String,
    /// Stop was asked for.
    pub stopped: bool,
    pub left: Left,
}

/// What an import that failed left in the database.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Left {
    #[default]
    Nothing,
    /// The new table, with no rows: MySQL and MariaDB commit a CREATE TABLE as they run it.
    Table,
    /// That or nothing: the connection went before the server answered the CREATE TABLE.
    MaybeTable,
    /// Every row, or none: the connection went before the server answered the COMMIT.
    MaybeRows,
    /// Any of the rows: the table only passes them on, to other servers or to files, and those
    /// don't keep all of them or none (ClickHouse).
    SomeRows,
    /// Every row: it was a view on the table that failed, once they were in it (ClickHouse).
    Rows,
}

impl Refused {
    pub(crate) fn plain(message: impl Into<String>) -> Self {
        Refused { row: None, message: message.into(), stopped: false, left: Left::Nothing }
    }
}

/// One INSERT of these rows, as it runs.
pub fn insert_sql(d: Dialect, load: &Load, rows: &[(u64, Vec<Option<String>>)]) -> String {
    match d {
        // Its rows come after it, all of them.
        Dialect::Clickhouse => return super::clickhouse_driver::import::insert_sql(load),
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => {}
    }
    let values: Vec<String> = rows
        .iter()
        .map(|(_, row)| {
            let literals: Vec<String> = row
                .iter()
                .zip(&load.columns)
                .map(|(v, c)| v.as_ref().map_or_else(|| "NULL".to_owned(), |v| d.file_literal(c.takes, v)))
                .collect();
            format!("({})", literals.join(", "))
        })
        .collect();
    insert_of(d, load, &format!("VALUES\n  {}", values.join(",\n  ")))
}

/// An INSERT of the rows `these` gives, a VALUES or a SELECT, and what happens to one whose
/// key is there already.
pub(super) fn insert_of(d: Dialect, load: &Load, these: &str) -> String {
    let names: Vec<String> = load.columns.iter().map(|c| d.quote(&c.name)).collect();
    let mut sql = format!("INSERT INTO {} ({}) {these}", d.qualified(&load.table), names.join(", "));
    let others: Vec<&String> =
        load.columns.iter().map(|c| &c.name).filter(|c| !load.key.contains(c)).collect();
    let keys: Vec<String> = load.key.iter().map(|c| d.quote(c)).collect();
    match (load.conflict, d) {
        (Conflict::Stop, _) => {}
        // It keeps no key that another row could be in the way of.
        (_, Dialect::Clickhouse) => {}
        (_, _) if load.key.is_empty() => {}
        (Conflict::Skip, Dialect::Mysql) => {
            sql.push_str(&format!("\nON DUPLICATE KEY UPDATE {} = {}", keys[0], keys[0]));
        }
        (Conflict::Update, Dialect::Mysql) if !others.is_empty() => {
            let sets: Vec<String> =
                others.iter().map(|c| format!("{} = VALUES({})", d.quote(c), d.quote(c))).collect();
            sql.push_str(&format!("\nON DUPLICATE KEY UPDATE {}", sets.join(", ")));
        }
        (Conflict::Update, Dialect::Mysql) => {
            sql.push_str(&format!("\nON DUPLICATE KEY UPDATE {} = {}", keys[0], keys[0]));
        }
        (Conflict::Update, Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb) if !others.is_empty() => {
            let sets: Vec<String> =
                others.iter().map(|c| format!("{} = EXCLUDED.{}", d.quote(c), d.quote(c))).collect();
            sql.push_str(&format!("\nON CONFLICT ({}) DO UPDATE SET {}", keys.join(", "), sets.join(", ")));
        }
        (Conflict::Skip | Conflict::Update, Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb) => {
            sql.push_str(&format!("\nON CONFLICT ({}) DO NOTHING", keys.join(", ")))
        }
    }
    sql
}

/// Writes the rows, all or none: a row refused, or `stop` set between
/// INSERTs, and nothing is kept (but MySQL's new table). `progress` hears
/// how many rows have gone in so far.
pub async fn write(
    session: &Session,
    load: &Load,
    stop: &AtomicBool,
    progress: impl Fn(u64) + Send + Sync,
) -> Result<u64, Refused> {
    session.takes(Want::Import).map_err(|f| Refused::plain(f.message))?;
    session.driver().import(load, stop, &progress).await
}

/// The sequences there already where a new table's id takes its numbers from one: see
/// [`Dialect::identity_column`].
pub async fn sequences(reader: &ReadOnly) -> Result<Vec<String>, Failure> {
    let session = reader.as_session();
    let sql = match session.dialect() {
        Dialect::Duckdb => {
            "SELECT sequence_name FROM duckdb_sequences() \
             WHERE database_name = current_database() AND schema_name = current_schema()"
        }
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Clickhouse => {
            return Ok(Vec::new());
        }
    };
    Ok(session.driver().lookup(sql.into()).await?.into_iter().flatten().collect())
}

/// Which of `values`, by their place, a column wouldn't hold as they're written. Only ClickHouse
/// changes a value to make it fit; the others refuse it, and with it the import.
pub async fn changed(reader: &ReadOnly, column: &Column, values: &[&str]) -> Result<HashSet<usize>, Failure> {
    let session = reader.as_session();
    match session.dialect() {
        Dialect::Clickhouse => {
            super::clickhouse_driver::made::changed(session.driver(), &column.type_name, values).await
        }
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => Ok(HashSet::new()),
    }
}

/// Which of `tuples` `table` holds in `columns`, compared as the database
/// prints its values (PostgreSQL and DuckDB), or as it compares them (MySQL and SQLite).
/// Bytes and bits are asked for, and given back, as [`Dialect::file_bytes`] has them.
pub async fn present(
    reader: &ReadOnly,
    table: &TableRef,
    columns: &[Column],
    tuples: &[Vec<String>],
) -> Result<HashSet<Vec<String>>, Failure> {
    let session = reader.as_session();
    let d = session.dialect();
    let mut found = HashSet::new();
    for chunk in tuples.chunks(lookup(d)) {
        let sql = present_sql(d, table, columns, chunk);
        let rows = session.driver().lookup(sql).await?;
        found.extend(rows);
    }
    Ok(found)
}

fn present_sql(d: Dialect, table: &TableRef, columns: &[Column], tuples: &[Vec<String>]) -> String {
    let vs: Vec<String> = (0..columns.len()).map(|i| format!("v{i}")).collect();
    // Bytes compared as bytes are in a column of their own, beside the text that names them.
    let as_bytes = |c: &Column| match d {
        Dialect::Mysql | Dialect::Sqlite => matches!(c.takes, Takes::Bytes | Takes::Bits),
        Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => false,
    };
    let bytes: Vec<usize> = (0..columns.len()).filter(|&i| as_bytes(&columns[i])).collect();
    let all: Vec<String> = vs.iter().cloned().chain(bytes.iter().map(|i| format!("b{i}"))).collect();
    let matches: Vec<String> = columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let there = format!("x.{}", d.quote(&c.name));
            match d {
                // In the one form, whichever the server is set to print them in.
                Dialect::Postgres if c.takes == Takes::Bytes => {
                    format!("'\\x' || encode({there}, 'hex') = t.v{i}")
                }
                Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => {
                    format!("{} = t.v{i}", d.as_text(&there))
                }
                Dialect::Mysql | Dialect::Sqlite if as_bytes(c) => format!("{there} = t.b{i}"),
                Dialect::Mysql | Dialect::Sqlite => format!("{there} = t.v{i}"),
            }
        })
        .collect();
    let exists = format!("EXISTS (SELECT 1 FROM {} x WHERE {})", d.qualified(table), matches.join(" AND "));
    let tuple = |t: &Vec<String>| {
        let texts = t.iter().map(|v| d.file_literal(Takes::Text, v));
        let bytes =
            bytes.iter().map(|&i| match (columns[i].takes, d.file_literal(columns[i].takes, &t[i])) {
                // A BIT is compared as a number.
                (Takes::Bits, bits) => format!("{bits} + 0"),
                (Takes::Bytes | Takes::Text | Takes::Trimmed, bytes) => bytes,
            });
        texts.chain(bytes).collect::<Vec<_>>()
    };
    match d {
        Dialect::Mysql | Dialect::Clickhouse => {
            let rows: Vec<String> = tuples
                .iter()
                .enumerate()
                .map(|(n, t)| {
                    let values = tuple(t);
                    let named: Vec<String> = if n == 0 {
                        values.iter().zip(&all).map(|(value, v)| format!("{value} AS {v}")).collect()
                    } else {
                        values
                    };
                    format!("SELECT {}", named.join(", "))
                })
                .collect();
            format!("SELECT t.{} FROM ({}) AS t WHERE {exists}", vs.join(", t."), rows.join(" UNION ALL "))
        }
        Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb => {
            let rows: Vec<String> = tuples.iter().map(|t| format!("({})", tuple(t).join(", "))).collect();
            let values = rows.join(", ");
            match d {
                Dialect::Postgres | Dialect::Duckdb => format!(
                    "SELECT t.{} FROM (VALUES {values}) AS t({}) WHERE {exists}",
                    vs.join(", t."),
                    all.join(", ")
                ),
                Dialect::Mysql | Dialect::Sqlite | Dialect::Clickhouse => format!(
                    "WITH t({}) AS (VALUES {values}) SELECT {} FROM t WHERE {exists}",
                    all.join(", "),
                    vs.join(", ")
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::TestPool;
    use crate::model::{Draft, Driver};

    async fn shop() -> (tempfile::TempDir, Session) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("i.sqlite3");
        crate::sample::create_sqlite(&path, 5).await.unwrap();
        let mut d = Draft::new();
        d.set_driver(Driver::Sqlite);
        d.path = path.display().to_string();
        let (session, _) = crate::db::open(&d.to_config(false).unwrap(), None).await.unwrap();
        let Some(TestPool::Sqlite(pool)) = session.driver().test_pool() else { unreachable!() };
        sqlx::raw_sql("CREATE UNIQUE INDEX plans_name ON plans (name)").execute(pool).await.unwrap();
        (dir, session)
    }

    fn plans(rows: &[(u64, &str, &str)], conflict: Conflict) -> Load {
        Load {
            table: TableRef { schema: None, name: "plans".into(), is_view: false },
            create: None,
            columns: vec!["name".into(), "monthly_price".into()],
            key: vec!["name".into()],
            conflict,
            rows: rows
                .iter()
                .map(|(n, name, price)| (*n, vec![Some(name.to_string()), Some(price.to_string())]))
                .collect(),
        }
    }

    async fn prices(session: &Session) -> Vec<(String, String)> {
        let Some(TestPool::Sqlite(pool)) = session.driver().test_pool() else { unreachable!() };
        sqlx::query_as("SELECT name, CAST(monthly_price AS TEXT) FROM plans ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn rows_go_in_together_or_not_at_all() {
        let (_dir, session) = shop().await;
        let stop = AtomicBool::new(false);
        let many: Vec<(u64, String, String)> =
            (0..1200).map(|i| (i + 2, format!("p{i}"), "9".to_owned())).collect();
        let rows: Vec<(u64, &str, &str)> =
            many.iter().map(|(n, a, b)| (*n, a.as_str(), b.as_str())).collect();
        let seen = std::sync::Mutex::new(Vec::new());
        let n = write(&session, &plans(&rows, Conflict::Stop), &stop, |done| seen.lock().unwrap().push(done))
            .await
            .unwrap();
        assert_eq!(n, 1200);
        assert_eq!(*seen.lock().unwrap(), [500, 1000, 1200]);
        assert_eq!(prices(&session).await.len(), 1203);

        // Row 4 is a plan already there: the database refuses it, and names the row.
        let (_dir, session) = shop().await;
        let rows = [(2, "gold", "999"), (3, "silver", "599"), (4, "growth", "1")];
        let refused = write(&session, &plans(&rows, Conflict::Stop), &stop, |_| {}).await.unwrap_err();
        assert_eq!(refused.row, Some(4), "{refused:?}");
        assert!(refused.message.contains("UNIQUE"), "{refused:?}");
        assert_eq!(prices(&session).await.len(), 3, "nothing kept");
    }

    #[tokio::test]
    async fn a_row_already_there_is_skipped_or_updated() {
        let (_dir, session) = shop().await;
        let stop = AtomicBool::new(false);
        let rows = [(2, "gold", "999"), (3, "growth", "199")];
        write(&session, &plans(&rows, Conflict::Skip), &stop, |_| {}).await.unwrap();
        let now = prices(&session).await;
        assert!(
            now.contains(&("growth".into(), "149".into())) && now.contains(&("gold".into(), "999".into()))
        );
        write(&session, &plans(&rows, Conflict::Update), &stop, |_| {}).await.unwrap();
        assert!(prices(&session).await.contains(&("growth".into(), "199".into())));
    }

    #[tokio::test]
    async fn a_new_table_and_stop() {
        let (_dir, session) = shop().await;
        let mut load = plans(&[(2, "a", "1")], Conflict::Stop);
        load.table.name = "fresh".into();
        load.create = Some("CREATE TABLE \"fresh\" (\"name\" TEXT, \"monthly_price\" NUMERIC)".into());
        load.key.clear();
        assert_eq!(write(&session, &load, &AtomicBool::new(false), |_| {}).await.unwrap(), 1);
        load.table.name = "fresher".into();
        load.create = Some("CREATE TABLE \"fresher\" (\"name\" TEXT, \"monthly_price\" NUMERIC)".into());
        let stopped = write(&session, &load, &AtomicBool::new(true), |_| {}).await.unwrap_err();
        assert!(stopped.stopped);
        let Some(TestPool::Sqlite(pool)) = session.driver().test_pool() else { unreachable!() };
        let tables: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_schema WHERE name LIKE 'fresh%'")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(tables, ["fresh"], "the stopped one's CREATE TABLE went with it");
    }

    #[tokio::test]
    async fn lookups_find_what_the_table_holds() {
        let (_dir, session) = shop().await;
        let reader = session.read_only();
        let plans = TableRef { schema: None, name: "plans".into(), is_view: false };
        let asked: Vec<Vec<String>> =
            ["growth", "premium", "it's"].iter().map(|v| vec![v.to_string()]).collect();
        let found = present(&reader, &plans, &["name".into()], &asked).await.unwrap();
        assert_eq!(found, HashSet::from([vec!["growth".to_owned()]]));
        let ids: Vec<Vec<String>> = ["1", "7"].iter().map(|v| vec![v.to_string()]).collect();
        let found = present(&reader, &plans, &["id".into()], &ids).await.unwrap();
        assert_eq!(found, HashSet::from([vec!["1".to_owned()]]));
        let pairs =
            vec![vec!["1".to_owned(), "starter".to_owned()], vec!["2".to_owned(), "starter".to_owned()]];
        let found = present(&reader, &plans, &["id".into(), "name".into()], &pairs).await.unwrap();
        assert_eq!(found, HashSet::from([pairs[0].clone()]));
    }

    /// Bytes are asked for as bytes, and named by the text that came in; a lookup's text is as it was.
    #[test]
    fn a_lookup_of_bytes_compares_them_as_bytes() {
        let t = TableRef { schema: None, name: "t".into(), is_view: false };
        let key = [Column { takes: Takes::Bytes, ..Column::from("id") }, "n".into()];
        let asks = |d: Dialect, id: &str| present_sql(d, &t, &key, &[vec![id.into(), "7".into()]]);
        assert_eq!(
            asks(Dialect::Sqlite, "X'AB'"),
            "WITH t(v0, v1, b0) AS (VALUES ('X''AB''', '7', X'AB')) SELECT v0, v1 FROM t \
             WHERE EXISTS (SELECT 1 FROM \"t\" x WHERE x.\"id\" = t.b0 AND x.\"n\" = t.v1)"
        );
        assert_eq!(
            asks(Dialect::Mysql, "0xAB"),
            "SELECT t.v0, t.v1 FROM (SELECT '0xAB' AS v0, '7' AS v1, 0xAB AS b0) AS t \
             WHERE EXISTS (SELECT 1 FROM `t` x WHERE x.`id` = t.b0 AND x.`n` = t.v1)"
        );
        assert_eq!(
            asks(Dialect::Postgres, "\\xab"),
            "SELECT t.v0, t.v1 FROM (VALUES ('\\xab', '7')) AS t(v0, v1) WHERE EXISTS (SELECT 1 FROM \"t\" x \
             WHERE '\\x' || encode(x.\"id\", 'hex') = t.v0 AND x.\"n\"::text = t.v1)"
        );
        let bits = [Column { takes: Takes::Bits, ..Column::from("on") }];
        let asks = present_sql(Dialect::Mysql, &t, &bits, &[vec!["0x1".into()]]);
        assert!(asks.contains("'0x1' AS v0, 0x01 + 0 AS b0") && asks.contains("x.`on` = t.b0"), "{asks}");
    }

    #[test]
    fn inserts_say_what_to_do_with_a_row_already_there() {
        let rows = [(2, "gold", "999")];
        let pg = |c| insert_sql(Dialect::Postgres, &plans(&rows, c), &plans(&rows, c).rows);
        assert_eq!(
            pg(Conflict::Stop),
            "INSERT INTO \"plans\" (\"name\", \"monthly_price\") VALUES\n  ('gold', '999')"
        );
        assert!(pg(Conflict::Skip).ends_with("\nON CONFLICT (\"name\") DO NOTHING"));
        assert!(pg(Conflict::Update).ends_with(
            "\nON CONFLICT (\"name\") DO UPDATE SET \"monthly_price\" = EXCLUDED.\"monthly_price\""
        ));
        let my = |c| insert_sql(Dialect::Mysql, &plans(&rows, c), &plans(&rows, c).rows);
        assert!(my(Conflict::Skip).ends_with("\nON DUPLICATE KEY UPDATE `name` = `name`"));
        assert!(
            my(Conflict::Update)
                .ends_with("\nON DUPLICATE KEY UPDATE `monthly_price` = VALUES(`monthly_price`)")
        );
    }
}
