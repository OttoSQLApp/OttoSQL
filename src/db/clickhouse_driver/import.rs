//! Writing a file's rows into a table, as one INSERT (WS-13).
//!
//! ClickHouse has no transactions, but keeps all of an INSERT or none of it while its rows are
//! one block to it: it's told not to split them. A row it refuses, a Stop and a connection cut
//! halfway all leave nothing (tried with 1.5 million rows on 26.3 and 26.12, 29 Dec 2026). A
//! materialized view that fails is the one exception: the table has the rows by then.
//!
//! Every value goes as text, and the INSERT's own SELECT makes it the column's type, as was asked
//! about before ([`super::made`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;

use super::made::Made;
use super::said::{Said, Trouble};
use super::server::{Server, With};
use super::stop::{Going, Running};
use crate::db::browse::TableRef;
use crate::db::dialect::Dialect;
use crate::db::driver::Target as _;
use crate::db::import::{Left, Load, Refused};

const D: Dialect = Dialect::Clickhouse;
/// Rows sent at a time.
const PIECE: usize = 2000;
/// How often what's gone is told, and Stop looked at.
const TICK: Duration = Duration::from_millis(50);
/// How long a Stop waits to hear whether it was in time.
const UNTIL_STOPPED: Duration = Duration::from_secs(10);

/// How text is read where the server is asked about values, and where they're written.
pub(super) const READ: [(&str, &str); 2] =
    [("cast_string_to_date_time_mode", "best_effort"), ("date_time_input_format", "best_effort")];
const WRITE: [(&str, &str); 11] = [
    READ[0],
    READ[1],
    // As one block, however many there are.
    ("min_insert_block_size_rows", "1000000000"),
    ("min_insert_block_size_bytes", "0"),
    ("max_insert_block_size", "1000000000"),
    ("max_insert_threads", "1"),
    // Answered once they're in, not once they're queued.
    ("async_insert", "0"),
    ("wait_for_async_insert", "1"),
    // And once the servers a Distributed table passes them on to have them.
    ("distributed_foreground_insert", "1"),
    // The same file twice is twice the rows, as anywhere. A table that has copies would drop the
    // second one and say it's done. The first is asked about an INSERT that has a SELECT, as this
    // one has.
    ("deduplicate_insert_select", "disable"),
    ("deduplicate_insert", "disable"),
];

/// The INSERT, which its rows come after.
pub(crate) fn insert_sql(load: &Load) -> String {
    let columns = |each: &dyn Fn(usize) -> String| -> String {
        (0..load.columns.len()).map(each).collect::<Vec<_>>().join(", ")
    };
    format!(
        "INSERT INTO {} ({})\nSELECT {}\nFROM input('{}')\nFORMAT RowBinary",
        D.qualified(&load.table),
        columns(&|at| D.quote(&load.columns[at].name)),
        columns(&|at| Made::of(&load.columns[at].type_name).sql(&format!("c{}", at + 1))),
        columns(&|at| format!("c{} Nullable(String)", at + 1)),
    )
}

/// The rows as `RowBinary` has them: each value after a byte that says it's there and its length.
fn pieces(load: &Load) -> Result<Vec<(Bytes, u64)>, Refused> {
    let columns: Vec<Made> = load.columns.iter().map(|c| Made::of(&c.type_name)).collect();
    let piece = |rows: &[(u64, Vec<Option<String>>)]| {
        let mut out = Vec::new();
        for (number, row) in rows {
            for ((value, made), column) in row.iter().zip(&columns).zip(&load.columns) {
                let sent = match value {
                    Some(value) => made.sent(value),
                    None if made.nullable => None,
                    None => Some(String::new()),
                };
                match (value, sent) {
                    (None, None) => out.push(1),
                    (Some(_), Some(sent)) => {
                        out.push(0);
                        length(sent.len(), &mut out);
                        out.extend(sent.as_bytes());
                    }
                    (_, _) => {
                        let why = format!("it has nothing {} can be made of", column.name);
                        return Err(Refused { row: Some(*number), ..Refused::plain(why) });
                    }
                }
            }
        }
        Ok((Bytes::from(out), rows.len() as u64))
    };
    let mut all = vec![(Bytes::from_static(b"\n"), 0)];
    for rows in load.rows.chunks(PIECE) {
        all.push(piece(rows)?);
    }
    Ok(all)
}

/// Seven bits to a byte, the lowest first, each but the last with its top bit set.
fn length(mut n: usize, out: &mut Vec<u8>) {
    while n > 0x7F {
        out.push((n & 0x7F) as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

pub(super) async fn import(
    server: &Server,
    load: &Load,
    stop: &AtomicBool,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<u64, Refused> {
    let stopped = || Refused { stopped: true, ..Refused::plain("Stopped.") };
    let rows = pieces(load)?;
    if stop.load(Ordering::Relaxed) {
        return Err(stopped());
    }
    // It's there as soon as it's run, whatever becomes of the rows.
    let mut made = Left::Nothing;
    if let Some(create) = &load.create {
        server
            .ask_with(create, With::default(), Some(0), None)
            .await
            .map_err(|e| refused(e, load, Left::MaybeTable))?;
        made = Left::Table;
    }
    let gone = Arc::new(AtomicU64::new(0));
    let refused = match rows_into(server, load, rows, &gone, stop, progress).await {
        Ok(rows) => return Ok(rows),
        Err(refused) => refused,
    };
    Err(match refused.left {
        // Until it had them all, it hadn't passed any on.
        Left::Nothing if load.create.is_none() && gone.load(Ordering::Relaxed) == load.rows.len() as u64 => {
            let keeps = keeps_all_or_none(server, &load.table).await;
            let left = if keeps { Left::Nothing } else { Left::SomeRows };
            Refused { left, stopped: refused.stopped && keeps, ..refused }
        }
        Left::Nothing => Refused { left: made, ..refused },
        _ => refused,
    })
}

/// Whether a table keeps the rows itself, all of an INSERT or none. Others pass them on, to
/// other servers, files or another database, and some may have them when the rest are refused.
async fn keeps_all_or_none(server: &Server, table: &TableRef) -> bool {
    let database =
        table.schema.as_deref().map_or("currentDatabase()".to_owned(), |name| D.text_literal(name));
    let sql = format!(
        "SELECT match(engine, 'MergeTree$|^(Memory|Log|TinyLog|StripeLog)$') FROM system.tables \
         WHERE database = {database} AND name = {}",
        D.text_literal(&table.name)
    );
    match server.ask_with(&sql, With::default(), None, None).await {
        // One that isn't there has none.
        Ok(got) => got.rows.first().is_none_or(|row| row[0].as_deref() == Some("1")),
        Err(_) => false,
    }
}

async fn rows_into(
    server: &Server,
    load: &Load,
    rows: Vec<(Bytes, u64)>,
    gone: &Arc<AtomicU64>,
    stop: &AtomicBool,
    progress: &(dyn Fn(u64) + Send + Sync),
) -> Result<u64, Refused> {
    let total = load.rows.len() as u64;
    let sql = insert_sql(load);
    let running = Running::on(server);
    // Let go of before its end, as when the window's closed, it's stopped on the server too.
    let going = Going::on(running.clone());
    let mut asked = Box::pin(server.fill(&sql, rows, gone.clone(), &WRITE, &running.id));
    let mut stopping: Option<Instant> = None;
    let done = loop {
        tokio::select! {
            done = &mut asked => break done,
            () = tokio::time::sleep(TICK) => {}
        }
        let sent = gone.load(Ordering::Relaxed);
        progress(sent);
        match stopping {
            None if !stop.load(Ordering::Relaxed) => {}
            // The server never has the last of them, so it keeps none.
            None if sent < total => return Err(Refused { stopped: true, ..Refused::plain("Stopped.") }),
            // It has them all, and may be done before it hears of this.
            None => {
                stopping = Some(Instant::now());
                let running = running.clone();
                tokio::spawn(async move { running.stop().await });
            }
            Some(since) if since.elapsed() > UNTIL_STOPPED => {
                let why = "the server didn't say whether it stopped in time";
                return Err(Refused { left: Left::MaybeRows, ..Refused::plain(why) });
            }
            Some(_) => {}
        }
    };
    going.0.over();
    let maybe = if gone.load(Ordering::Relaxed) < total { Left::Nothing } else { Left::MaybeRows };
    done.map_err(|trouble| refused(trouble, load, maybe))?;
    progress(total);
    Ok(total)
}

/// What was refused; or, when nobody answered, may have been done all the same and left `maybe`.
fn refused(trouble: Trouble, load: &Load, maybe: Left) -> Refused {
    match trouble {
        Trouble::Said(said) if said.stopped() => Refused { stopped: true, ..Refused::plain("Stopped.") },
        Trouble::Said(said) => of_said(&said, load),
        other => {
            let left = match &other {
                Trouble::Lost(_) | Trouble::HungUp | Trouble::Stranger { .. } => maybe,
                Trouble::NoWay(_) | Trouble::Ours(_) | Trouble::Said(_) => Left::Nothing,
            };
            let failure = other.into_failure();
            Refused { left, ..Refused::plain(failure.hint.unwrap_or(failure.message)) }
        }
    }
}

/// Its own words, but for the row, which it counts from the first that was sent.
fn of_said(said: &Said, load: &Load) -> Refused {
    let message = &said.message;
    if let Some(view) = &said.view {
        return Refused { left: Left::Rows, ..Refused::plain(format!("{view}: {message}")) };
    }
    const AT: &str = " at row ";
    let row = message.split_once(AT).and_then(|(before, after)| {
        let digits = after.find(|c: char| !c.is_ascii_digit()).unwrap_or(after.len());
        let at: usize = after[..digits].parse().ok()?;
        let (number, _) = load.rows.get(at.checked_sub(1)?)?;
        Some((*number, format!("{before}{}", &after[digits..])))
    });
    match row {
        Some((number, message)) => Refused { row: Some(number), ..Refused::plain(message) },
        None => Refused::plain(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_length_is_written_seven_bits_at_a_time() {
        for (n, bytes) in [
            (0, &[0][..]),
            (127, &[127]),
            (128, &[0x80, 1]),
            (300, &[0xAC, 2]),
            (2_097_152, &[0x80, 0x80, 0x80, 1]),
        ] {
            let mut out = Vec::new();
            length(n, &mut out);
            assert_eq!(out, bytes, "{n}");
        }
    }
}
