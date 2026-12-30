//! Writing a file's rows into a table of a DuckDB file, as one transaction (WS-13).
//!
//! - **By way of a table of its own.** DuckDB takes 30,000 rows a second written out in SQL,
//!   and ten times that from a table its loader fills (tried 26 Dec 2026). So the rows of each
//!   INSERT go into a temporary table of text first, which only this connection has and which
//!   goes with it, and the INSERT takes them from there. DuckDB makes each value the column's
//!   type then, as it does one that's written out.
//! - **Nothing to go back to.** DuckDB has no savepoints, and a row it refuses ends the
//!   transaction with all that was in it. So the row is found by starting again: the same
//!   rows up to the INSERT that was refused, and from there one at a time.
//! - **Nothing in a UNION.** NULL as text becomes a UNION's text that's NULL, which isn't NULL
//!   itself. So such a column's type is asked for, and only a value is made it.
//! - **Rows that point at each other.** It refuses a row whose foreign key is of a row in the
//!   same INSERT, and takes the two one after the other. So when all of them go in one at a
//!   time, that's the import done.
//!
//! DuckDB works on a thread of its own, which asks for the rows as it needs them. When nobody's
//! there to answer, as the window has gone, nothing is kept.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc as answers;

use duckdb::types::Value;
use tokio::sync::mpsc as questions;

use super::engine::Conn;
use super::read::{Trouble, working};
use crate::db::dialect::Dialect;
use crate::db::import::{BATCH, Load, Refused, insert_of};

const D: Dialect = Dialect::Duckdb;

/// The temporary table's name, longer than the target's so never the same: without a schema,
/// as a new table is written, `INSERT INTO` one of that name would find this first.
fn held(load: &Load) -> String {
    format!("{} ottosql import", load.table.name)
}

type Row = Vec<Option<String>>;

/// What the thread is given when it asks for an INSERT's rows.
enum Next {
    Rows(Vec<Row>),
    /// There are no more.
    End,
    Stop,
}

/// Why nothing was kept.
enum Halt {
    Stopped,
    /// Something else than a row.
    Refused(Trouble),
    /// The INSERT that was refused, counting from 0.
    Insert(usize, Trouble),
    /// The row that was, by its place among all of them.
    Row(usize, Trouble),
}

impl From<Trouble> for Halt {
    fn from(trouble: Trouble) -> Self {
        Halt::Refused(trouble)
    }
}

impl From<duckdb::Error> for Halt {
    fn from(e: duckdb::Error) -> Self {
        Halt::Refused(e.into())
    }
}

/// Writes the rows on `conn` in a transaction begun with `begin`; all of them, or nothing.
pub(super) async fn import(
    conn: Conn,
    begin: &'static str,
    load: &Load,
    stop: &AtomicBool,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<u64, Refused> {
    let inserts: Vec<_> = load.rows.chunks(BATCH).collect();
    let as_sent = |(_, row): &(u64, Row)| -> Row {
        row.iter().zip(&load.columns).map(|(v, c)| v.as_ref().map(|v| D.file_text(c.takes, v))).collect()
    };
    let (ask, mut asked) = questions::unbounded_channel::<usize>();
    let (give, given) = answers::channel::<Next>();
    let into = Load {
        table: load.table.clone(),
        create: load.create.clone(),
        columns: load.columns.clone(),
        key: load.key.clone(),
        conflict: load.conflict,
        rows: vec![],
    };
    let writing = Writing { held: held(load), into };
    let work = working(conn, None, move |conn| {
        let next = |n| match ask.send(n) {
            Ok(()) => given.recv().unwrap_or(Next::Stop),
            Err(_) => Next::Stop,
        };
        Ok(writing.all(conn, begin, &next))
    });
    let answer = async move {
        let mut most = 0;
        while let Some(n) = asked.recv().await {
            // The ones before it are in. Starting again to find a row isn't going back.
            if n > most {
                most = n;
                progress((n * BATCH).min(load.rows.len()) as u64);
            }
            let next = match inserts.get(n) {
                _ if stop.load(Ordering::Relaxed) => Next::Stop,
                Some(rows) => Next::Rows(rows.iter().map(as_sent).collect()),
                None => Next::End,
            };
            let _ = give.send(next);
        }
    };
    let ((_, done), ()) = tokio::join!(work, answer);
    match done.map_err(Halt::Refused).and_then(|done| done) {
        Ok(()) => Ok(load.rows.len() as u64),
        Err(Halt::Stopped) => Err(Refused { stopped: true, ..Refused::plain("Stopped.") }),
        Err(Halt::Refused(trouble) | Halt::Insert(_, trouble)) => Err(Refused::plain(said(trouble))),
        Err(Halt::Row(at, trouble)) => {
            Err(Refused { row: load.rows.get(at).map(|(n, _)| *n), ..Refused::plain(said(trouble)) })
        }
    }
}

struct Writing {
    /// What's asked for, without its rows.
    into: Load,
    /// The name of the table that holds them.
    held: String,
}

impl Writing {
    /// Writes them, and once more to find the row when an INSERT is refused for one of them.
    fn all(&self, conn: &Conn, begin: &str, next: &dyn Fn(usize) -> Next) -> Result<(), Halt> {
        match self.once(conn, begin, usize::MAX, next) {
            Err(Halt::Insert(_, Trouble::DuckDb(said))) if said.in_the_way() => {
                Err(Halt::Refused(Trouble::DuckDb(said)))
            }
            Err(Halt::Insert(n, _)) => self.once(conn, begin, n, next),
            done => done,
        }
    }

    /// In one transaction, with the rows of the INSERTs from `singly` on one at a time.
    fn once(
        &self,
        conn: &Conn,
        begin: &str,
        singly: usize,
        next: &dyn Fn(usize) -> Next,
    ) -> Result<(), Halt> {
        conn.raw().execute_batch(begin)?;
        let done = self.rows(conn, singly, next).and_then(|()| {
            conn.still_going().map_err(Trouble::from)?;
            Ok(conn.raw().execute_batch("COMMIT")?)
        });
        if done.is_err() {
            // Over already, where it was the COMMIT that failed.
            let _ = conn.raw().execute_batch("ROLLBACK");
        }
        done
    }

    fn rows(&self, conn: &Conn, singly: usize, next: &dyn Fn(usize) -> Next) -> Result<(), Halt> {
        if let Some(create) = &self.into.create {
            conn.raw().execute_batch(create)?;
        }
        let from = self.from(conn)?;
        let one = insert_of(D, &self.into, &format!("{from} LIMIT 1 OFFSET ?"));
        let all = insert_of(D, &self.into, &from);
        let mut whole = None;
        for n in 0.. {
            let rows = match next(n) {
                Next::Rows(rows) => rows,
                Next::End => break,
                Next::Stop => return Err(Halt::Stopped),
            };
            let count = rows.len();
            self.hold(conn, rows)?;
            if n < singly {
                // Made ready once, as DuckDB may have to be asked which table a name is.
                let sql = match &mut whole {
                    Some(sql) => sql,
                    none => none.insert(conn.ready(&all)?.1.into_owned()),
                };
                conn.raw().execute_batch(sql).map_err(|e| Halt::Insert(n, e.into()))?;
            } else {
                let (mut one, _) = conn.ready(&one)?;
                for at in 0..count {
                    let place = [Value::BigInt(at as i64)];
                    one.execute(duckdb::params_from_iter(place))
                        .map_err(|e| Halt::Row(n * BATCH + at, e.into()))?;
                }
            }
        }
        Ok(())
    }

    /// The columns' names, quoted. The temporary table's are the same, as DuckDB names the one
    /// whose value won't do.
    fn names(&self) -> Vec<String> {
        self.into.columns.iter().map(|c| D.quote(&c.name)).collect()
    }

    /// The SELECT of what's held.
    fn from(&self, conn: &Conn) -> Result<String, Trouble> {
        let names = self.names();
        let there = format!("SELECT {} FROM {}", names.join(", "), D.qualified(&self.into.table));
        let there = conn.ready(&there)?.1.into_owned();
        let (_, types) = conn.columns(&there)?;
        let values: Vec<String> = names
            .into_iter()
            .zip(types)
            .map(|(name, type_name)| match type_name.starts_with("UNION(") {
                true => format!("CASE WHEN {name} IS NOT NULL THEN CAST({name} AS {type_name}) END"),
                false => name,
            })
            .collect();
        Ok(format!("SELECT {} FROM temp.main.{}", values.join(", "), D.quote(&self.held)))
    }

    /// Puts an INSERT's rows in the temporary table, in place of the last one's.
    fn hold(&self, conn: &Conn, rows: Vec<Row>) -> Result<(), Trouble> {
        let columns: Vec<String> = self.names().iter().map(|c| format!("{c} VARCHAR")).collect();
        let table = D.quote(&self.held);
        let make = format!("CREATE OR REPLACE TEMP TABLE temp.main.{table} ({})", columns.join(", "));
        conn.raw().execute_batch(&make)?;
        let mut into = conn.raw().appender_to_catalog_and_db(&self.held, "temp", "main")?;
        for row in rows {
            let values = row.into_iter().map(|v| v.map_or(Value::Null, Value::Text));
            into.append_row(duckdb::appender_params_from_iter(values))?;
        }
        Ok(into.flush()?)
    }
}

/// Why, plainly where it's one of DuckDB's own ways.
fn said(trouble: Trouble) -> String {
    if let Trouble::DuckDb(said) = &trouble {
        if said.in_the_way() {
            return "Another tab or window is changing the same table. Commit or roll back there first."
                .to_owned();
        }
        if said.pointed_at() {
            return "Rows in another table point at this one, and DuckDB can't update a key, unique, \
                    indexed or list column of such a row, even to what it has already. Leave those \
                    columns out, or skip the rows that are there."
                .to_owned();
        }
    }
    trouble.into_failure().message
}
