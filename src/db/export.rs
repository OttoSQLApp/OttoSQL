//! Reading rows whole for export (proposal 22): a table's, those the Filters bar
//! leaves in the order it shows them, a run of them by place, or a query's, run
//! again. All of it reads on a [`ReadOnly`], in a transaction that can only
//! read, as one SELECT streamed a row at a time, so a table of any size fits.
//! Filter and sort text passes [`check::filter_text`], as the Filters panel's
//! does (AI-11); a query has to pass [`check::rerunnable`].

use std::io::Write;

use super::browse::{self, Dialect, Shape, TableRef};
use super::check;
use super::clause::RowsView;
use super::dialect::Reading;
use super::stop::Stop;
use super::stored::{Stored, Whole};
use super::structure::Item;
use super::{Failure, ReadOnly};
use crate::export::{Column, Format, Options, Writer};

/// Which rows to read. There's one an export, so the variants' sizes don't matter.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum Rows {
    /// A table's, filtered and sorted as `view` says: `limit` of them from
    /// `offset`, or all.
    Table { table: TableRef, shape: Shape, view: RowsView, offset: u64, limit: Option<u64> },
    /// What a query returns, all of it.
    Query { sql: String },
}

/// Reads the rows, handing each to `each` as it comes, until they're done,
/// `stop` is asked, or `each` fails. Returns how many were read.
pub async fn read(
    reader: &ReadOnly,
    rows: &Rows,
    stop: &Stop,
    mut each: impl FnMut(Vec<Option<Whole>>) -> Result<(), Failure> + Send,
) -> Result<u64, Failure> {
    let session = reader.as_session();
    let d = session.dialect();
    let reading = Reading { begin: d.begin_read_only(), settings: &[] };
    match rows {
        Rows::Table { table, shape, view, offset, limit } => {
            check::filter_text(&view.filter, d)?;
            check::filter_text(&view.order, d)?;
            let sql = browse::whole_sql(d, table, shape, view, *offset, *limit);
            let mut each = |mut row: Vec<Option<Whole>>| {
                // What the columns that round their numbers have after the rest.
                let numbers = row.split_off(shape.columns.len().min(row.len()));
                let rounded = row.iter_mut().zip(&shape.columns).filter(|(_, c)| d.rounds(c));
                for ((value, _), number) in rounded.zip(numbers) {
                    if let (Some(value), Some(number)) = (value, number) {
                        value.stored = number.parse().ok().map(Stored::Single);
                    }
                }
                each(row)
            };
            // A page has the rows it shows. All of them come once in any order, the quickest.
            let page = *offset > 0 || limit.is_some();
            let how = page.then(|| browse::as_stored(d, shape, view)).flatten();
            session.driver().stream(how.unwrap_or(reading), sql, false, stop, &mut each).await
        }
        Rows::Query { sql } => {
            let sql = check::rerunnable(sql, d)?.to_owned();
            session.driver().stream(reading, sql, true, stop, &mut each).await
        }
    }
}

/// What makes a table again, but for its rows.
#[derive(Clone, Debug, PartialEq)]
pub struct Script {
    /// The sequences it takes numbers from, then its CREATE TABLE, indexes and comments.
    pub create: String,
    /// Its triggers, which go after the rows, or they'd run over them.
    pub triggers: String,
}

/// Reads what makes a table again, as it is now.
pub async fn script(reader: &ReadOnly, table: &TableRef) -> Result<Script, Failure> {
    let catalog = reader.as_session().catalog();
    let structure = catalog.structure(table).await?;
    let make = catalog.numbering(table).await?.make;
    let (mut create, mut triggers) = (Vec::new(), Vec::new());
    for (line, items) in structure.ddl.split('\n').zip(&structure.lines) {
        let of_a_trigger = items.iter().any(|item| matches!(item, Item::Trigger(_)));
        if of_a_trigger { &mut triggers } else { &mut create }.push(line);
    }
    let mut create = create.join("\n").trim_end().to_owned();
    if let (Dialect::Mysql, Some(schema)) = (reader.dialect(), &table.schema) {
        // MariaDB says which database a default's sequence is in. The table is made in
        // whichever it's loaded into, its sequence beside it.
        let home = format!("nextval({}.", Dialect::Mysql.quote(schema));
        create = create.replace(&home, "nextval(");
    }
    let create = make.into_iter().chain([create]).collect::<Vec<_>>().join("\n\n");
    Ok(Script { create, triggers: triggers.join("\n") })
}

/// Writes the rows to `out` as `options` say, and hands it back with how many there were.
/// `each` is told the number so far after every row, and can end it by failing.
///
/// A table's SQL that makes the table too ends with what has its numbering go on from where it
/// is, read once the rows have been, so no row added meanwhile is past it, and its triggers.
pub async fn write<W: Write + Send>(
    reader: &ReadOnly,
    rows: &Rows,
    columns: Vec<Column>,
    mut options: Options,
    out: W,
    stop: &Stop,
    mut each: impl FnMut(u64) -> Result<(), Failure> + Send,
) -> Result<(u64, W), Failure> {
    let io = |e: std::io::Error| Failure::plain(format!("Couldn't write it: {e}"));
    let made = match rows {
        Rows::Table { table, .. } if options.format == Format::Sql && options.create.is_some() => {
            let script = script(reader, table).await?;
            options.create = Some(script.create);
            Some((table, script.triggers))
        }
        _ => None,
    };
    let mut writer = Writer::new(out, options, reader.dialect(), columns).map_err(io)?;
    let mut n = 0;
    read(reader, rows, stop, |row| {
        n += 1;
        writer.row(&row).map_err(io)?;
        each(n)
    })
    .await?;
    if let Some((table, triggers)) = made {
        let go_on = reader.as_session().catalog().numbering(table).await?.go_on.join("\n");
        let after: Vec<String> = [go_on, triggers].into_iter().filter(|sql| !sql.is_empty()).collect();
        if !after.is_empty() {
            writer.after(&after.join("\n\n")).map_err(io)?;
        }
    }
    Ok((n, writer.finish().map_err(io)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Session, TestPool};
    use crate::model::{Draft, Driver};

    async fn sample() -> (tempfile::TempDir, Session, ReadOnly) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.sqlite3");
        crate::sample::create_sqlite(&path, 25).await.unwrap();
        let mut d = Draft::new();
        d.set_driver(Driver::Sqlite);
        d.path = path.display().to_string();
        let (session, _) = crate::db::open(&d.to_config(false).unwrap(), None).await.unwrap();
        let reader = session.read_only();
        (dir, session, reader)
    }

    async fn table_rows(
        session: &Session,
        reader: &ReadOnly,
        view: RowsView,
        offset: u64,
        limit: Option<u64>,
    ) -> Result<Vec<Vec<Option<Whole>>>, Failure> {
        let table = TableRef { schema: None, name: "customers".into(), is_view: false };
        let shape = browse::shape(session, &table, None).await.unwrap();
        let mut got = Vec::new();
        let rows = Rows::Table { table, shape, view, offset, limit };
        read(reader, &rows, &Stop::new(), |row| {
            got.push(row);
            Ok(())
        })
        .await?;
        Ok(got)
    }

    #[tokio::test]
    async fn a_table_is_read_whole_in_the_order_shown() {
        let (_dir, session, reader) = sample().await;
        let Some(TestPool::Sqlite(pool)) = session.driver().test_pool() else { unreachable!() };
        let long = "x".repeat(5000);
        sqlx::query("UPDATE customers SET notes = ?1 WHERE id = 3").bind(&long).execute(pool).await.unwrap();
        sqlx::query("UPDATE customers SET notes = x'00ff' WHERE id = 4").execute(pool).await.unwrap();

        let all = table_rows(&session, &reader, RowsView::default(), 0, None).await.unwrap();
        assert_eq!(all.len(), 25);
        let notes = 8;
        assert_eq!(all[2][notes].as_deref(), Some(long.as_str()), "not cut at 1,000 characters");
        assert_eq!(all[3][notes].as_deref(), Some("0x00FF"), "binary as hex");

        let view = RowsView { filter: "id > 20".into(), order: "id DESC".into() };
        let some = table_rows(&session, &reader, view.clone(), 0, None).await.unwrap();
        let ids: Vec<&str> = some.iter().filter_map(|r| r[0].as_deref()).collect();
        assert_eq!(ids, ["25", "24", "23", "22", "21"]);
        let placed = table_rows(&session, &reader, view, 1, Some(2)).await.unwrap();
        let ids: Vec<&str> = placed.iter().filter_map(|r| r[0].as_deref()).collect();
        assert_eq!(ids, ["24", "23"]);
        let skipped = table_rows(&session, &reader, RowsView::default(), 23, None).await.unwrap();
        assert_eq!(skipped.len(), 2, "an offset with no limit");
    }

    #[tokio::test]
    async fn a_filter_is_checked_as_the_filters_panel_s_is() {
        let (_dir, session, reader) = sample().await;
        let view = RowsView { filter: "load_extension('x') IS NULL".into(), order: String::new() };
        let refused = table_rows(&session, &reader, view, 0, None).await.unwrap_err();
        assert!(refused.message.contains("load_extension"), "{refused:?}");
    }

    #[tokio::test]
    async fn a_query_runs_again_only_when_it_only_reads() {
        let (_dir, session, reader) = sample().await;
        let mut got = Vec::new();
        let stop = Stop::new();
        let sql = "SELECT id, x'0a0b' AS raw FROM customers WHERE id <= 3 ORDER BY id;";
        let n = read(&reader, &Rows::Query { sql: sql.into() }, &stop, |row| {
            got.push(row);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(n, 3);
        let first: Vec<_> = got[0].iter().map(|v| v.as_deref()).collect();
        assert_eq!(first, [Some("1"), Some("0x0A0B")]);

        for sql in ["DELETE FROM customers", "SELECT 1; SELECT 2", "SELECT load_extension('x')"] {
            let rows = Rows::Query { sql: sql.into() };
            assert!(read(&reader, &rows, &stop, |_| Ok(())).await.is_err(), "{sql}");
        }
        let Some(TestPool::Sqlite(pool)) = session.driver().test_pool() else { unreachable!() };
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM customers").fetch_one(pool).await.unwrap();
        assert_eq!(count, 25);
    }

    #[tokio::test]
    async fn a_failing_write_stops_the_read() {
        let (_dir, session, reader) = sample().await;
        let table = TableRef { schema: None, name: "customers".into(), is_view: false };
        let shape = browse::shape(&session, &table, None).await.unwrap();
        let rows = Rows::Table { table, shape, view: RowsView::default(), offset: 0, limit: None };
        let mut seen = 0;
        let failed = read(&reader, &rows, &Stop::new(), |_| {
            seen += 1;
            if seen == 3 { Err(Failure::plain("disk full")) } else { Ok(()) }
        })
        .await
        .unwrap_err();
        assert_eq!((failed.message.as_str(), seen), ("disk full", 3));
    }
}
