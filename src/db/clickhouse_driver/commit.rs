//! Making a commit's changes, and finding out what came of each (reports/ClickHouse.md,
//! "Editing rows").
//!
//! What's run is what the window shows, to the letter. A statement that turns out to be about a
//! row that isn't there any more is told of, with where the row is now, and it's the window that
//! writes another.
//!
//! ClickHouse has no transactions, so whatever can be found out before is: that each value will
//! be kept as it's written, that each row is still as it was seen, and that no change of someone
//! else's is stuck and holding up the rest. New rows go first, all of a table's or none.
//!
//! A change to rows that are there goes on by itself once it's asked for, a piece of the table at
//! a time. It's followed by its name, which is what tells how far it is, stops it, and says in the
//! end which pieces took it. The server has moved a row when it isn't in a piece any more; the
//! statement then finds nothing, and nobody's told (of 150 in a table that was being filled, 113
//! on 26.3 and 48 on 26.12, 29 Dec 2026). But a piece that took a change is named after it, so
//! that's how it's known.
//!
//! A login may have the right to its tables and not to the server's lists of changes and pieces.
//! It waits for its change without knowing how far it is, and the rows are counted instead.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use futures_util::future::{BoxFuture, join_all};

use super::catalog::database_of;
use super::edits::{Address, HERE, like, look, near, new_sql, value_sql};
use super::made::{self, Made};
use super::said::Trouble;
use super::server::{Server, With};
use super::{ClickhouseDriver, OF_THE_TABLE, reading};
use crate::db::Failure;
use crate::db::browse::{Column, KeyPart, Row, RowKey, TableRef, is_cut};
use crate::db::dialect::{Dialect, unwrapped};
use crate::db::write::{Changed, CommitFailure, Pause, Rows, Statement, Together, Watch, unanswered};

const D: Dialect = Dialect::Clickhouse;

/// How long between looks at how far a change is: at first, and at most.
pub(super) const SOON: Duration = Duration::from_millis(10);
pub(super) const LATER: Duration = Duration::from_millis(250);
/// What's over by then needn't be said.
pub(super) const A_MOMENT: Duration = Duration::from_secs(1);
/// How long a server that can't be reached is asked again how a change is doing. It goes on
/// there meanwhile.
pub(super) const UNTIL_BACK: Duration = Duration::from_secs(20);
/// Rows looked for at a time by where they are, and by what's in them.
const BY_PLACE: usize = 500;
const BY_VALUES: usize = 8;

/// For a statement that's as long as its changes are many.
pub(super) const LONG: [(&str, &str); 3] = [
    ("max_query_size", "1000000000"),
    ("max_ast_elements", "10000000"),
    ("max_expanded_ast_elements", "10000000"),
];
const INSERTS: [(&str, &str); 7] = [
    LONG[0],
    // Answered once they're in, not once they're queued.
    ("async_insert", "0"),
    ("wait_for_async_insert", "1"),
    // And once the servers a Distributed table passes them on to have them.
    ("distributed_foreground_insert", "1"),
    // The same row twice is two rows, as anywhere. A table that has copies, as each has in
    // ClickHouse Cloud, would drop the second one and say it's done. The older setting for it,
    // `insert_deduplicate`, does nothing any more unless this one says so (26.3 and later).
    ("deduplicate_insert", "disable"),
    // NULL is never made a default without a word.
    ("input_format_null_as_default", "0"),
    ("input_format_values_interpret_expressions", "1"),
];
/// Values as they're read when nothing's set, which is how a change reads them below 26.12.
const PLAIN: [(&str, &str); 3] =
    [("cast_string_to_date_time_mode", "basic"), ("date_time_input_format", "basic"), LONG[0]];

/// What stops a commit.
pub(super) enum End {
    /// Someone pressed Stop.
    Stopped,
    /// Said as it is, before anything was sent or whatever was.
    Said {
        message: String,
        hint: Option<String>,
    },
    /// Why the rest weren't made, after what was: "the server ran out of memory for them".
    Because {
        why: String,
        hint: Option<String>,
    },
    /// These rows have been moved.
    Moved(Vec<((usize, usize), RowKey)>),
    /// Nobody knows whether it was done.
    Doubt(Failure),
    Broke(Failure),
}

impl End {
    fn said(message: impl Into<String>) -> End {
        End::Said { message: message.into(), hint: None }
    }

    /// A refusal of the server's as the rest of a sentence, with its own words behind it.
    fn because(name: &str, message: String) -> End {
        let (why, hint) = in_short(name, message);
        End::Because { why, hint }
    }

    /// Before anything was sent there's nothing to say of what was saved.
    pub(super) fn first(self) -> End {
        match self {
            End::Because { why, hint } => {
                let mut rest = why.chars();
                let first = rest.next().into_iter().flat_map(char::to_uppercase);
                End::Said { message: first.chain(rest).collect(), hint }
            }
            other => other,
        }
    }

    /// `trouble` with what only reads, so that nothing has come of it.
    pub(super) fn asking(trouble: Trouble) -> End {
        match trouble {
            Trouble::Said(said) => End::Because { why: said.message, hint: None },
            other => End::Broke(other.into_failure()),
        }
    }
}

struct Commit<'a> {
    driver: &'a ClickhouseDriver,
    server: &'a Server,
    edits: &'a [Statement],
    /// How many changes to tables come after them.
    later: usize,
    watch: &'a Watch,
    /// Which rows of which statements are in.
    landed: Vec<(usize, usize)>,
    /// How many of the statements the server has been sent.
    sent: usize,
}

pub(super) async fn commit(
    driver: &ClickhouseDriver,
    edits: &[Statement],
    later: usize,
    watch: &Watch,
) -> Result<(), CommitFailure> {
    let mut commit =
        Commit { driver, server: &driver.server, edits, later, watch, landed: Vec::new(), sent: 0 };
    let end = commit.all().await;
    watch.hears_stop(false);
    end.map_err(|end| commit.failed(end))
}

impl<'a> Commit<'a> {
    async fn all(&mut self) -> Result<(), End> {
        let rights = self.check().await?;
        for (n, statement) in self.edits.iter().enumerate() {
            if self.watch.was_stopped() {
                return Err(End::Stopped);
            }
            self.sent = n;
            match statement.together.as_deref() {
                Some(what) => match &what.rows {
                    Rows::New(rows) => self.insert(n, statement, rows.len()).await?,
                    Rows::Old(rows) => self.change(n, statement, what, rows, rights).await?,
                },
                None => self.insert(n, statement, 1).await?,
            }
        }
        Ok(())
    }

    // ---- Before anything's sent ----

    /// Finds out all that can be: whether the server's lists of changes and pieces can be read is
    /// part of it.
    async fn check(&self) -> Result<bool, End> {
        let mut rights = true;
        let all = || self.edits.iter().enumerate().filter_map(|(n, s)| Some((n, s.together.as_deref()?)));
        for (_, what) in all() {
            self.values(what).await?;
        }
        let mut moved = Vec::new();
        for (n, what) in all() {
            let Rows::Old(rows) = &what.rows else { continue };
            rights &= earlier(self.server, self.watch, self.on(what), Behind::Now)
                .await
                .map_err(End::first)?
                .is_some();
            moved.extend(self.moved(n, what, rows, rights).await?);
        }
        if moved.is_empty() { Ok(rights) } else { Err(End::Moved(moved)) }
    }

    /// Which of the rows are somewhere else than their statement says, once the server is done
    /// putting together the pieces they're in.
    async fn moved(
        &self,
        n: usize,
        what: &Together,
        rows: &[Changed],
        rights: bool,
    ) -> Result<Vec<((usize, usize), RowKey)>, End> {
        let all: Vec<&Changed> = rows.iter().collect();
        let mut now = self.places(what, &all).await?;
        while rights && self.waited(&what.table, now.iter().flatten().map(|at| at.part.as_str())).await? {
            now = self.places(what, &all).await?;
        }
        let mut moved = Vec::new();
        for (at, now) in now.into_iter().enumerate() {
            match now {
                Some(now) if Address::of(&rows[at].key).as_ref() == Some(&now) => {}
                Some(now) => moved.push(((n, at), key(now))),
                None => return Err(not_as_seen(&rows[at])),
            }
        }
        Ok(moved)
    }

    /// Waits while any of `parts` is being put together with others. A change that's asked for
    /// then has to wait for that too, and finds the piece gone by its name. Whether it had to
    /// wait.
    async fn waited(&self, table: &TableRef, parts: impl Iterator<Item = &str>) -> Result<bool, End> {
        let parts: HashSet<String> = parts.map(|part| D.text_literal(part)).collect();
        let sql = format!(
            "SELECT count() FROM system.merges WHERE database = {{p1:String}} AND table = {{p2:String}} \
             AND NOT is_mutation AND hasAny(source_part_names, [{}])",
            parts.into_iter().collect::<Vec<_>>().join(", ")
        );
        let of = [database_of(self.server, table), table.name.as_str()];
        let mut wait = SOON;
        let mut waited = false;
        let done = loop {
            match self.server.ask_with(&sql, reading(&[LONG[0]], &of), None, None).await {
                Ok(got) if number(&got.rows).is_some_and(|merges| merges > 0) => {}
                Ok(_) | Err(Trouble::Said(_)) => break Ok(waited),
                Err(other) => break Err(End::asking(other)),
            }
            if self.watch.was_stopped() {
                break Err(End::Stopped);
            }
            waited = true;
            self.watch.hears_stop(true);
            self.watch.waits_for(Some(Pause::Merge));
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(LATER);
        };
        self.watch.hears_stop(false);
        self.watch.waits_for(None);
        done
    }

    /// Whether each value would be kept as it's written: ClickHouse makes 44 of 300 in a column of
    /// a byte, and says nothing.
    async fn values(&self, what: &Together) -> Result<(), End> {
        let mut by_column: BTreeMap<usize, Vec<Option<&str>>> = BTreeMap::new();
        let given: Vec<&(usize, Option<String>)> = match &what.rows {
            Rows::New(rows) => rows.iter().flatten().collect(),
            Rows::Old(rows) => rows.iter().filter_map(|row| row.to.as_ref()).flatten().collect(),
        };
        for (at, value) in given {
            by_column.entry(*at).or_default().push(value.as_deref());
        }
        for (at, values) in by_column {
            let column = &what.columns[at];
            let (name, t) = (&column.name, column.type_name.as_str());
            if values.contains(&None) && !takes_null(t) {
                return Err(End::said(format!("{name} ({}) takes no NULL.", D.type_label(t))));
            }
            let values: Vec<&str> = values.into_iter().flatten().collect();
            if let Some(why) = values.iter().find_map(|value| made::misfit(name, t, value)) {
                return Err(End::said(why));
            }
            let changed = made::changed(self.driver, t, &values).await;
            let changed = match changed {
                Ok(changed) => changed,
                Err(f) if f.broken => return Err(End::Broke(f)),
                Err(f) => {
                    return Err(self.unreadable(name, t, &values).await?.unwrap_or(End::said(f.message)));
                }
            };
            if let Some(first) = changed.iter().min() {
                return Err(End::said(self.becomes(name, t, values[*first]).await?));
            }
            self.as_written(column, &values, matches!(what.rows, Rows::New(_))).await?;
        }
        Ok(())
    }

    /// The first of the values that the server won't even be asked about, as a word that's none
    /// of an `Enum`'s: it says so without saying which column's.
    async fn unreadable(&self, name: &str, t: &str, values: &[&str]) -> Result<Option<End>, End> {
        for value in values {
            match made::changed(self.driver, t, &[value]).await {
                Ok(_) => {}
                Err(f) if f.broken => return Err(End::Broke(f)),
                Err(_) => return Ok(Some(End::said(self.becomes(name, t, value).await?))),
            }
        }
        Ok(None)
    }

    /// What the server would make of a value that it wouldn't keep, in words.
    async fn becomes(&self, name: &str, t: &str, value: &str) -> Result<String, End> {
        let shown = made::short(value);
        let label = D.type_label(t);
        let Some(literal) = Made::of(t).literal(value) else {
            return Ok(format!("{shown} can't be read as what {name} ({label}) holds."));
        };
        let sql = format!("SELECT toString(CAST({literal}, {}))", D.text_literal(t));
        match self.server.ask_with(&sql, reading(&PLAIN, &[]), None, None).await {
            Ok(got) => {
                let there = got.rows.first().and_then(|row| row.first()?.as_deref()).unwrap_or("NULL");
                Ok(format!(
                    "{shown} doesn't fit in {name} ({label}): ClickHouse would store {}.",
                    made::short(there)
                ))
            }
            Err(Trouble::Said(_)) => Ok(format!("{shown} can't be read as what {name} ({label}) holds.")),
            Err(other) => Err(End::asking(other)),
        }
    }

    /// Those that are written another way than they were typed, a list or a time with its zone,
    /// and numbers with a point, are asked about once more, just as the statement has them.
    async fn as_written(&self, column: &Column, values: &[&str], new: bool) -> Result<(), End> {
        let (name, t) = (&column.name, column.type_name.as_str());
        let made = Made::of(t);
        let sql = if new { new_sql } else { value_sql };
        let written = values.iter().map(|value| (*value, sql(column, Some(value))));
        let whole = |sql: &str| sql.len() < 16 && sql.bytes().all(|b| b.is_ascii_digit() || b == b'-');
        let plain = |sql: &str| sql.starts_with('\'') || unwrapped(t).contains("Int") || whole(sql);
        let odd: Vec<(&str, String)> = written.filter(|(_, sql)| !plain(sql)).collect();
        let whole = D.text_literal(t);
        for some in odd.chunks(100) {
            let one = |(_, sql): &(&str, String)| {
                let utc = if made.is_moment() { ", 'UTC'" } else { "" };
                format!("toString(CAST({sql}, {whole})), toString(CAST({sql}, {whole}){utc})")
            };
            let sql = format!("SELECT {}", some.iter().map(one).collect::<Vec<_>>().join(", "));
            let refused = |value: &str| {
                let label = D.type_label(t);
                End::said(format!("{} can't be read as what {name} ({label}) holds.", made::short(value)))
            };
            let row = match self.server.ask_with(&sql, reading(&PLAIN, &[]), None, None).await {
                Ok(got) => got.rows.into_iter().next().unwrap_or_default(),
                Err(Trouble::Said(_)) => return Err(refused(some[0].0)),
                Err(other) => return Err(End::asking(other)),
            };
            for (n, (value, _)) in some.iter().enumerate() {
                let text = |at: usize| row.get(at).and_then(|v| v.as_deref()).unwrap_or_default();
                if !made.same(value, text(2 * n), text(2 * n + 1)) {
                    return Err(refused(value));
                }
            }
        }
        Ok(())
    }

    // ---- Where rows are ----

    /// Where each of the rows is now, if it's still as it was seen. First looked for where it was,
    /// and then by all that was in it. Of several that are the same in everything each has one
    /// of its own, whichever it is.
    async fn places(&self, what: &Together, rows: &[&Changed]) -> Result<Vec<Option<Address>>, End> {
        let mut now: Vec<Option<Address>> = vec![None; rows.len()];
        let mut taken: HashSet<Address> = HashSet::new();
        let was: Vec<Option<Address>> = rows.iter().map(|row| Address::of(&row.key)).collect();
        let there = self.at(what, was.iter().flatten()).await?;
        for (n, at) in was.iter().enumerate() {
            if let Some(at) = at
                && there.get(at).is_some_and(|row| same(rows[n], row))
                && taken.insert(at.clone())
            {
                now[n] = Some(at.clone());
            }
        }
        // The rest, those that are alike together.
        let mut left: Vec<(&Changed, Vec<usize>)> = Vec::new();
        for n in (0..rows.len()).filter(|n| now[*n].is_none()) {
            match left.iter_mut().find(|(row, _)| row.was == rows[n].was) {
                Some((_, all)) => all.push(n),
                None => left.push((rows[n], vec![n])),
            }
        }
        for some in left.chunks(BY_VALUES) {
            let looks = some.iter().map(|(row, all)| self.alike(what, row, all.len(), &taken));
            let found = join_all(looks).await;
            for ((_, all), found) in some.iter().zip(found) {
                for (n, at) in all.iter().zip(found?) {
                    taken.insert(at.clone());
                    now[*n] = Some(at);
                }
            }
        }
        Ok(now)
    }

    /// The rows that are at these places.
    async fn at(
        &self,
        what: &Together,
        places: impl Iterator<Item = &Address>,
    ) -> Result<HashMap<Address, Row>, End> {
        let mut there = HashMap::new();
        for some in places.collect::<Vec<_>>().chunks(BY_PLACE) {
            let parts: HashSet<String> = some.iter().map(|at| D.text_literal(&at.part)).collect();
            let parts: Vec<String> = parts.into_iter().collect();
            let at: Vec<String> = some.iter().map(|at| at.sql()).collect();
            let which = format!("_part IN ({}) AND {HERE} IN ({})", parts.join(", "), at.join(", "));
            there.extend(self.look(what, &which).await?);
        }
        Ok(there)
    }

    /// Up to `count` rows that are just as this one was seen, other than those `taken`.
    async fn alike(
        &self,
        what: &Together,
        row: &Changed,
        count: usize,
        taken: &HashSet<Address>,
    ) -> Result<Vec<Address>, End> {
        // One that was never read whole could be any.
        if row.was.len() != what.columns.len() || row.was.iter().any(Option::is_none) {
            return Ok(Vec::new());
        }
        let near = near(what, row).map(|near| format!("{near} AND ")).unwrap_or_default();
        // A few more, for those that are only alike in what could be asked.
        let which = format!("{near}{} LIMIT {}", like(&what.columns, row), count + taken.len() + 50);
        let found = self.look(what, &which).await?.into_iter();
        let mut found: Vec<Address> =
            found.filter(|(at, there)| same(row, there) && !taken.contains(at)).map(|(at, _)| at).collect();
        let part = row.was.iter().flatten().flatten().any(|text| is_cut(text));
        if part && found.len() > count {
            return Err(End::said(format!(
                "More than one row looks like {} as far as a cell shows, so which of them to change isn't \
                 sure. Nothing was saved. Reload the table to see where it is now.",
                row.name
            )));
        }
        found.truncate(count);
        Ok(found)
    }

    /// Rows as a page shows them, and where each is.
    async fn look(&self, what: &Together, which: &str) -> Result<Vec<(Address, Row)>, End> {
        let (sql, settings) = (look(what, which), [OF_THE_TABLE, LONG[0], LONG[1], LONG[2]]);
        let asked = self.server.ask_with(&sql, reading(&settings, &[]), None, None).await;
        let rows = asked.map_err(End::asking)?.rows;
        let row = |row: Row| {
            let mut values = row.into_vec().into_iter();
            let mut next = || values.next().flatten().map(String::from).unwrap_or_default();
            let at = Address { part: next(), offset: next() };
            (at, values.collect::<Row>())
        };
        Ok(rows.into_iter().map(row).collect())
    }

    // ---- New rows ----

    async fn insert(&mut self, n: usize, statement: &Statement, rows: usize) -> Result<(), End> {
        let with = With { settings: &INSERTS, ..With::default() };
        let landed = (0..rows).map(|row| (n, row));
        self.sent = n + 1;
        match self.server.ask_with(&statement.sql, with, Some(0), None).await {
            Ok(_) => {
                self.landed.extend(landed);
                Ok(())
            }
            Err(Trouble::Said(said)) => {
                let Some(view) = &said.view else { return Err(End::because(&said.name, said.message)) };
                // By its name alone where it's beside the table.
                let table = statement.together.as_deref().map(|what| database_of(self.server, &what.table));
                let beside = table.and_then(|database| view.strip_prefix(database)?.strip_prefix('.'));
                let view = beside.unwrap_or(view);
                self.landed.extend(landed);
                let it = if rows == 1 { "it" } else { "them" };
                let why = format!("{view} couldn't take {it} in: {}", said.message);
                Err(End::Because { why, hint: None })
            }
            Err(trouble @ (Trouble::Lost(_) | Trouble::HungUp | Trouble::Stranger { .. })) => {
                Err(End::Doubt(*unanswered(trouble.into_failure()).failure))
            }
            Err(other) => Err(End::Broke(other.into_failure())),
        }
    }

    // ---- Rows that are there ----

    fn on(&self, what: &'a Together) -> Table<'a> {
        Table { database: database_of(self.server, &what.table), name: &what.table.name }
    }

    /// Runs the one statement for `rows` and finds out which of them it changed.
    async fn change(
        &mut self,
        n: usize,
        statement: &Statement,
        what: &Together,
        rows: &[Changed],
        rights: bool,
    ) -> Result<(), End> {
        let on = self.on(what);
        let parts: Vec<Address> = rows.iter().filter_map(|row| Address::of(&row.key)).collect();
        if rights {
            let behind = earlier(self.server, self.watch, on, Behind::Now).await? == Some(true);
            if behind | self.waited(&what.table, parts.iter().map(|at| at.part.as_str())).await? {
                let moved = self.moved(n, what, rows, rights).await?;
                if !moved.is_empty() {
                    return Err(End::Moved(moved));
                }
            }
        }
        let (ran, fates) = if rights {
            let before: HashSet<String> = self.changes(on).await?.into_iter().map(|c| c.id).collect();
            self.sent = n + 1;
            let (ran, change) = self.follow(statement, rows, on, before).await?;
            let fates = self.fates(what, rows, on, change.as_ref(), ran.is_ok()).await;
            (ran, fates)
        } else {
            let before = self.count_alike(what, rows).await?;
            self.sent = n + 1;
            let ran = self.wait_for(statement, on).await?;
            let after = self.count_alike(what, rows).await;
            (ran, after.map(|after| by_count(rows, &before, &after)))
        };
        let fates = match fates {
            Ok(fates) => fates,
            Err(_) => vec![Fate::Unsure; rows.len()],
        };
        self.landed.extend((0..rows.len()).filter(|at| fates[*at] == Fate::Made).map(|at| (n, at)));
        if fates.iter().all(|fate| *fate == Fate::Made) {
            return Ok(());
        }
        ran?;
        if fates.contains(&Fate::Unsure) {
            return Err(End::Doubt(Failure::new(
                "The server doesn't say whether every change was made",
                "OttoSQL can't tell which of them were, so they're still staged. Refresh shows what's in \
                 the table now.",
            )));
        }
        // Moved before the statement came to them.
        let missed: Vec<usize> = (0..rows.len()).filter(|at| fates[*at] == Fate::Missed).collect();
        let all: Vec<&Changed> = missed.iter().map(|at| &rows[*at]).collect();
        let now = self.places(what, &all).await?;
        let mut moved = Vec::new();
        for (at, now) in missed.into_iter().zip(now) {
            match now {
                Some(now) => moved.push(((n, at), key(now))),
                None => return Err(not_as_seen(&rows[at])),
            }
        }
        Err(End::Moved(moved))
    }

    /// Asks for the change and follows it by its name until it's over. What came of it is said
    /// apart from whether it could be asked for at all.
    async fn follow(
        &self,
        statement: &Statement,
        rows: &[Changed],
        on: Table<'_>,
        before: HashSet<String>,
    ) -> Result<(Result<(), End>, Option<Change>), End> {
        self.ask_for(statement, false).await?;
        let first = rows.first().and_then(|row| Address::of(&row.key)).map(|at| D.text_literal(&at.part));
        let ours = |c: &Change| {
            !before.contains(&c.id) && first.as_ref().is_none_or(|p| c.command.contains(p.as_str()))
        };
        let mut found = None;
        for _ in 0..20 {
            // The connection may be gone by now, and the change isn't.
            let Ok(changes) = self.changes(on).await else { break };
            found = changes.into_iter().rev().find(ours);
            if found.is_some() {
                break;
            }
            tokio::time::sleep(SOON).await;
        }
        let Some(change) = found else { return Ok((Err(lost()), None)) };
        self.watch.hears_stop(true);
        let done = self.until_over(&change, rows, on).await;
        self.watch.hears_stop(false);
        Ok((done, Some(change)))
    }

    async fn until_over(&self, change: &Change, rows: &[Changed], on: Table<'_>) -> Result<(), End> {
        let now = format!(
            "SELECT is_done, is_killed, {FAILED}, toJSONString(parts_to_do_names), \
                    latest_fail_error_code_name FROM system.mutations \
             WHERE database = {{p1:String}} AND table = {{p2:String}} AND mutation_id = {{p3:String}}"
        );
        let work = self.work(rows, on).await;
        let mut wait = SOON;
        let mut unheard: Option<Instant> = None;
        loop {
            let of = [on.database, on.name, change.id.as_str()];
            let row = match self.server.ask_with(&now, reading(&[], &of), None, None).await {
                Ok(got) => got.rows.into_iter().next(),
                Err(Trouble::Said(said)) => return Err(End::Because { why: said.message, hint: None }),
                Err(_) if unheard.get_or_insert_with(Instant::now).elapsed() < UNTIL_BACK => {
                    tokio::time::sleep(LATER).await;
                    continue;
                }
                Err(_) => return Err(lost()),
            };
            unheard = None;
            let gone = || End::Because { why: "someone cancelled it on the server".to_owned(), hint: None };
            let Some(row) = row else { return Err(gone()) };
            let text = |at: usize| row.get(at).and_then(|v| v.as_deref()).unwrap_or_default();
            if text(1) == "1" {
                return Err(gone());
            }
            if text(0) == "1" {
                return Ok(());
            }
            let left: Vec<String> = serde_json::from_str(text(3)).unwrap_or_default();
            if !text(2).is_empty() {
                // It would be tried again and again, and hold up every later one.
                let (mut why, mut hint) = failed_there(text(4), text(2));
                let others = self.fails_with_others(on, &change.id).await;
                if others {
                    (why, hint) = one_of_them(on, &why, hint);
                }
                let since = Instant::now();
                return Err(match cancel(self.server, on, &[change.id.as_str()]).await {
                    Ok(()) => {
                        self.let_go(since, &work, &left, on).await?;
                        if others {
                            doubt_others(self.server, on).await;
                        }
                        End::Because { why, hint }
                    }
                    Err(cant) => End::Because { why: format!("{why}. {cant}"), hint },
                });
            }
            if let Some(since) = self.watch.stopped_at() {
                return Err(match cancel(self.server, on, &[change.id.as_str()]).await {
                    Ok(()) => {
                        self.let_go(since, &work, &left, on).await?;
                        End::Stopped
                    }
                    Err(cant) => End::Because { why: cant, hint: None },
                });
            }
            self.how_far(&work, &left, on).await;
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(LATER);
        }
    }

    async fn let_go(
        &self,
        since: Instant,
        work: &HashMap<String, u64>,
        left: &[String],
        on: Table<'_>,
    ) -> Result<(), End> {
        let ours = |piece: &str| work.contains_key(piece);
        let_go(self.server, self.watch, on, since, ours, || Box::pin(self.how_far(work, left, on))).await
    }

    /// Whether someone else's change to the table has failed too.
    async fn fails_with_others(&self, on: Table<'_>, id: &str) -> bool {
        let sql = format!(
            "SELECT count() FROM system.mutations WHERE database = {{p1:String}} AND table = {{p2:String}} \
             AND mutation_id != {{p3:String}} AND NOT is_done AND NOT is_killed AND {FAILED} != ''"
        );
        let of = [on.database, on.name, id];
        let asked = self.server.ask_with(&sql, reading(&[], &of), None, None).await;
        asked.is_ok_and(|got| number(&got.rows).is_some_and(|others| others > 0))
    }

    /// The rows in each of the pieces that have one to be changed.
    async fn work(&self, rows: &[Changed], on: Table<'_>) -> HashMap<String, u64> {
        const ROWS: &str = "SELECT name, rows FROM system.parts \
             WHERE database = {p1:String} AND table = {p2:String} AND active";
        let ours: HashSet<String> =
            rows.iter().filter_map(|r| Address::of(&r.key)).map(|at| at.part).collect();
        let asked = self.server.ask_with(ROWS, reading(&[], &[on.database, on.name]), None, None).await;
        let all = asked.map(|got| got.rows).unwrap_or_default();
        let one = |row: Row| {
            let mut row = row.into_vec().into_iter().flatten();
            Some((String::from(row.next()?), row.next()?.parse().ok()?))
        };
        all.into_iter().filter_map(one).filter(|(name, _)| ours.contains(name)).collect()
    }

    /// Tells how far it is: the rows of the pieces that are done, and of those being done as much
    /// as the server says.
    async fn how_far(&self, work: &HashMap<String, u64>, left: &[String], on: Table<'_>) {
        const DOING: &str = "SELECT source_part_names[1], progress FROM system.merges \
             WHERE database = {p1:String} AND table = {p2:String} AND is_mutation";
        let total: u64 = work.values().sum();
        if total == 0 {
            return;
        }
        let asked = self.server.ask_with(DOING, reading(&[], &[on.database, on.name]), None, None).await;
        let Ok(got) = asked else { return };
        let doing: HashMap<&str, f64> = got
            .rows
            .iter()
            .filter_map(|row| Some((row.first()?.as_deref()?, row.get(1)?.as_deref()?.parse().ok()?)))
            .collect();
        let to_do = |(name, rows): (&String, &u64)| match doing.get(name.as_str()) {
            Some(done) => *rows as f64 * (1.0 - done.clamp(0.0, 1.0)),
            None => *rows as f64,
        };
        let to_do: f64 = work.iter().filter(|(name, _)| left.contains(name)).map(to_do).sum();
        let percent = (100.0 * (1.0 - to_do / total as f64)).clamp(0.0, 99.0) as u8;
        // Never back.
        self.watch.reached(self.watch.percent().unwrap_or(0).max(percent));
    }

    /// The table's changes, the oldest first.
    async fn changes(&self, on: Table<'_>) -> Result<Vec<Change>, End> {
        const CHANGES: &str = "SELECT mutation_id, command, toJSONString(block_numbers.partition_id), \
                    toJSONString(arrayMap(n -> toString(n), block_numbers.number)) FROM system.mutations \
             WHERE database = {p1:String} AND table = {p2:String} ORDER BY create_time, mutation_id";
        let asked = self.server.ask_with(CHANGES, reading(&[], &[on.database, on.name]), None, None).await;
        let one = |row: Row| {
            let mut row = row.into_vec().into_iter().map(|v| v.map(String::from).unwrap_or_default());
            let mut next = || row.next().unwrap_or_default();
            let (id, command) = (next(), next());
            let list = |json: String| serde_json::from_str::<Vec<String>>(&json).unwrap_or_default();
            let (partitions, numbers) = (list(next()), list(next()));
            let number = |n: String| n.parse().unwrap_or(u64::MAX);
            Change {
                id,
                command,
                numbers: partitions.into_iter().zip(numbers.into_iter().map(number)).collect(),
            }
        };
        Ok(asked.map_err(End::asking)?.rows.into_iter().map(one).collect())
    }

    /// Sends the statement: `waits`, for the server to be done with it.
    async fn ask_for(&self, statement: &Statement, waits: bool) -> Result<(), End> {
        let (one, two) = if waits { ("1", "2") } else { ("0", "0") };
        let settings = [
            LONG[0],
            LONG[1],
            LONG[2],
            ("mutations_sync", one),
            ("lightweight_deletes_sync", two),
            // One that's listed among its changes, not another kind of delete.
            ("lightweight_delete_mode", "alter_update"),
        ];
        let with = With { settings: &settings, ..With::default() };
        match self.server.ask_with(&statement.sql, with, Some(0), None).await {
            Ok(_) => Ok(()),
            Err(Trouble::Said(said)) => Err(End::because(&said.name, said.message)),
            Err(trouble @ (Trouble::Lost(_) | Trouble::HungUp | Trouble::Stranger { .. })) => {
                Err(doubt(trouble.into_failure()))
            }
            Err(other) => Err(End::Broke(other.into_failure())),
        }
    }

    // ---- What came of it ----

    /// What became of each row's change, by the pieces the table has now, and had: one that took
    /// a change has its number at the end of its name.
    ///
    /// ClickHouse Cloud gives that number to those it was called off for as well, with their rows
    /// as they were (30 Dec 2026). So unless it went `through` to its end, they're looked at.
    async fn fates(
        &self,
        what: &Together,
        rows: &[Changed],
        on: Table<'_>,
        change: Option<&Change>,
        through: bool,
    ) -> Result<Vec<Fate>, End> {
        const PIECES: &str =
            "SELECT name, active FROM system.parts WHERE database = {p1:String} AND table = {p2:String}";
        let asked = self.server.ask_with(PIECES, reading(&[], &[on.database, on.name]), None, None).await;
        let names: Vec<(String, bool)> = asked
            .map_err(End::asking)?
            .rows
            .into_iter()
            .filter_map(|row| {
                let mut row = row.into_vec().into_iter().flatten();
                Some((row.next()?.into(), row.next()?.as_ref() == "1"))
            })
            .collect();
        let mut pieces: HashMap<(&str, u64, u64, u64), Vec<u64>> = HashMap::new();
        // Those in use, by the same.
        let mut used: HashMap<(&str, u64, u64, u64), &str> = HashMap::new();
        for (name, active) in &names {
            let Some(piece) = Piece::read(name) else { continue };
            pieces.entry(piece.same()).or_default().push(piece.version);
            if *active {
                used.insert(piece.same(), name);
            }
        }
        let mut fates = Vec::with_capacity(rows.len());
        for row in rows {
            let at = Address::of(&row.key);
            let piece = at.as_ref().and_then(|at| Piece::read(&at.part));
            let number = change.zip(piece.as_ref()).and_then(|(c, piece)| c.number(piece.partition));
            let versions = piece.as_ref().and_then(|piece| pieces.get(&piece.same()));
            fates.push(match (piece, number, versions) {
                (Some(piece), Some(number), Some(versions)) => {
                    match versions.iter().filter(|v| **v > piece.version).min() {
                        Some(next) if *next >= number => Fate::Made,
                        // Someone else's came first, and gave the piece another name.
                        Some(_) => Fate::Missed,
                        None if versions.contains(&piece.version) => Fate::Missed,
                        None => Fate::Unsure,
                    }
                }
                _ => Fate::Unsure,
            });
        }
        if !through {
            // A change leaves each row at its place in the piece.
            let mut places = HashMap::new();
            for (at, fate) in fates.iter_mut().enumerate().filter(|(_, fate)| **fate == Fate::Made) {
                let was = Address::of(&rows[at].key);
                let now = was.as_ref().and_then(|was| {
                    let part = used.get(&Piece::read(&was.part)?.same())?.to_string();
                    Some(Address { part, offset: was.offset.clone() })
                });
                match now {
                    Some(now) => drop(places.insert(at, now)),
                    None => *fate = Fate::Unsure,
                }
            }
            let there = self.at(what, places.values()).await?;
            for (at, place) in &places {
                // One that's deleted isn't there.
                if there.get(place).is_some_and(|row| unmade(&rows[*at], row)) {
                    fates[*at] = Fate::Missed;
                }
            }
        }
        // Where the server has forgotten the piece already, a row that isn't there any more as
        // it was has been changed. One that is could be another just like it.
        for (at, fate) in fates.iter_mut().enumerate().filter(|(_, fate)| **fate == Fate::Unsure) {
            if self.places(what, &[&rows[at]]).await?[0].is_none() {
                *fate = Fate::Made;
            }
        }
        Ok(fates)
    }

    /// For a login that can't be told more: runs the change and waits until it's over.
    async fn wait_for(&self, statement: &Statement, on: Table<'_>) -> Result<Result<(), End>, End> {
        // It can't be called off either, but nobody has to wait for it.
        self.watch.hears_stop(true);
        let asked = tokio::select! {
            asked = self.ask_for(statement, true) => Some(asked),
            () = self.watch.stopped() => None,
        };
        self.watch.hears_stop(false);
        let trouble = match asked {
            Some(Ok(())) => return Ok(Ok(())),
            Some(Err(trouble)) => trouble,
            None => {
                return Ok(Err(End::Doubt(Failure::new(
                    "Stopped waiting, but the server may still be making the changes, as this login can't cancel \
                     them",
                    "They're still staged. Refresh shows what's in the table now.",
                ))));
            }
        };
        Ok(Err(match trouble {
            // It failed on the rows, and waits there to be tried again.
            End::Because { why, hint } if why.contains("mutation '") || why.contains("KILL MUTATION") => {
                let id = why.split_once("mutation '").and_then(|(_, rest)| rest.split_once('\''));
                let kill = kill(on, &[id.map_or("…", |(id, _)| id)]);
                End::Because {
                    why: format!(
                        "the server couldn't make them. It holds up every later change to {} until someone \
                         who may cancels it: {kill}",
                        on.name
                    ),
                    hint: hint.or(Some(why)),
                }
            }
            // Nothing's been asked for, so there's nothing to look at.
            other => return Err(other),
        }))
    }

    /// How many rows there are just like each of these.
    async fn count_alike(&self, what: &Together, rows: &[Changed]) -> Result<Vec<u64>, End> {
        let mut all = Vec::with_capacity(rows.len());
        for some in rows.chunks(50) {
            let count = |row: &Changed| {
                let near = near(what, row).map(|near| format!("{near} AND ")).unwrap_or_default();
                format!("({near}{})", like(&what.columns, row))
            };
            let like: Vec<String> = some.iter().map(count).collect();
            let counts: Vec<String> =
                like.iter().enumerate().map(|(n, like)| format!("countIf({like}) AS ottosql_{n}")).collect();
            let table = D.qualified(&what.table);
            let sql = format!("SELECT {} FROM {table} WHERE {}", counts.join(", "), like.join(" OR "));
            let settings = [OF_THE_TABLE, LONG[0], LONG[1], LONG[2]];
            let got = self.server.ask_with(&sql, reading(&settings, &[]), None, None).await;
            let row = got.map_err(End::asking)?.rows.into_iter().next().unwrap_or_default();
            all.extend((0..some.len()).map(|n| {
                row.get(n).and_then(|v| v.as_deref()).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0)
            }));
        }
        Ok(all)
    }

    // ---- What's said ----

    fn failed(self, end: End) -> CommitFailure {
        let (made, all) = (Tally::of(self.edits, Some(&self.landed)), Tally::of(self.edits, None));
        let all = Tally { other: all.other + self.later, ..all };
        let nothing = self.landed.is_empty();
        let (rows_landed, edits, sent) = (self.landed, self.edits, Some(self.sent));
        let told = |failure: Failure| CommitFailure { told: true, ..failure.into() };
        let failed = match end {
            End::Stopped => told(Failure::plain(format!("Stopped. {}", all.stopped(made)))),
            End::Said { message, hint } => told(Failure { hint, ..Failure::plain(message) }),
            End::Because { why, hint } => {
                let but = if all.left(made) == 0 { ", but " } else { ": " };
                told(Failure { hint, ..Failure::plain(format!("{}{but}{why}", all.saved(made))) })
            }
            End::Moved(moved) => {
                let row = |(n, at): (usize, usize)| match &edits[n].together.as_deref()?.rows {
                    Rows::Old(rows) => Some(rows[at].name.as_str()),
                    Rows::New(_) => None,
                };
                let (one, its) = match &moved[..] {
                    [(at, _)] => (row(*at).unwrap_or("a row"), "its"),
                    _ => ("some of these rows", "their"),
                };
                let saved = all.in_words(made).map(|saved| format!("{saved}. ")).unwrap_or_default();
                let message = format!(
                    "{saved}The server has moved {one}, so {its} SQL is different now. Look at it, then \
                     commit again."
                );
                CommitFailure { moved, ..told(Failure::plain(message)) }
            }
            End::Doubt(failure) => CommitFailure { in_doubt: true, ..failure.into() },
            End::Broke(failure) if nothing => {
                let means = "Nothing was committed; your edits are still staged.";
                let hint = failure.hint.map_or(means.to_owned(), |how| format!("{how}. {means}"));
                Failure { hint: Some(hint), ..failure }.into()
            }
            End::Broke(failure) => {
                let message = format!("{}: the connection was lost", all.saved(made));
                told(Failure { message, ..failure })
            }
        };
        CommitFailure { rows_landed, sent, ..failed }
    }
}

/// Why a change failed the last time it was tried, if it did. One that was only being made
/// together with another that was cancelled is said to have failed too, and it goes on.
pub(super) const FAILED: &str = "if(latest_fail_error_code_name = 'ABORTED', '', latest_fail_reason)";

/// Which changes to a table are waited for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Behind {
    /// Those there are now.
    Now,
    /// Those that come meanwhile too.
    All,
    /// Those there are now, what puts ours back among them. Stop isn't heard any more.
    Back,
}

/// Waits until the server is done with changes to the table from before, someone else's. `None`
/// when the server's lists, of them and of the table's pieces, can't be read; or else whether it
/// had to wait.
///
/// The server makes all the changes that wait for a piece of the table in one go, and when one of
/// them fails it says so of each (30 Dec 2026). With theirs out of the way, what's said of ours is
/// ours. One of theirs that's stuck is told of, with how to call it off: one that has failed again
/// by now, or that the server leaves alone for a moment. But one that failed along with one of
/// ours has to fail again, as it may be fine without it, and 26.12 can take its time to try.
pub(super) async fn earlier(
    server: &Server,
    watch: &Watch,
    on: Table<'_>,
    which: Behind,
) -> Result<Option<bool>, End> {
    struct Seen {
        /// When it had failed the last time as this began, or along with ours.
        failed: String,
        with_ours: bool,
        /// Since when the server is at none of the table's changes.
        alone: Instant,
    }
    let sql = unfinished();
    let mut seen: HashMap<String, Seen> = HashMap::new();
    let (mut wait, mut waited) = (SOON, false);
    let done = 'over: loop {
        let rows = match server.ask_with(&sql, reading(&[], &[on.database, on.name]), None, None).await {
            Ok(got) => got.rows,
            Err(Trouble::Said(_)) => break Ok(None),
            Err(other) => break Err(End::asking(other)),
        };
        let mut failed = Vec::new();
        for [id, reason, code, time] in rows.iter().map(texts) {
            if !waited || which == Behind::All {
                seen.entry(id.clone()).or_insert_with(|| {
                    let with_ours = server.doubted(on.database, on.name, &id);
                    Seen {
                        with_ours: with_ours.is_some(),
                        failed: with_ours.unwrap_or_else(|| time.clone()),
                        alone: Instant::now(),
                    }
                });
            }
            failed.push((id, reason, code, time));
        }
        failed.retain(|(id, ..)| seen.contains_key(id));
        if failed.is_empty() {
            break Ok(Some(waited));
        }
        failed.retain(|(_, reason, ..)| !reason.is_empty());
        let at_work = !failed.is_empty() && at_work(server, on).await;
        for (id, reason, code, time) in failed {
            let Some(seen) = seen.get_mut(&id) else { continue };
            if at_work {
                seen.alone = Instant::now();
            }
            if seen.failed != time || !seen.with_ours && seen.alone.elapsed() >= A_MOMENT {
                let (why, hint) = failed_there(&code, &reason);
                break 'over Err(End::Because {
                    why: format!(
                        "an earlier change to {} failed and still holds up every later one. It has to be \
                         cancelled first: {}",
                        on.name,
                        kill(on, &[&id])
                    ),
                    hint: hint.or(Some(why)),
                });
            }
        }
        if which != Behind::Back {
            if watch.was_stopped() {
                break Err(End::Stopped);
            }
            watch.hears_stop(true);
            watch.waits_for(Some(Pause::Earlier));
        }
        waited = true;
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LATER);
    };
    if which != Behind::Back {
        watch.hears_stop(false);
        watch.waits_for(None);
    }
    done
}

/// The table's changes that aren't over, the oldest first: name, why it failed, what kind of
/// error that is, and when.
fn unfinished() -> String {
    format!(
        "SELECT mutation_id, {FAILED}, latest_fail_error_code_name, toString(latest_fail_time) \
         FROM system.mutations WHERE database = {{p1:String}} AND table = {{p2:String}} \
           AND NOT is_done AND NOT is_killed AND (SELECT count() FROM system.parts WHERE false) = 0 \
         ORDER BY create_time, mutation_id"
    )
}

fn texts<const N: usize>(row: &Row) -> [String; N] {
    std::array::from_fn(|at| row.get(at).and_then(|v| v.as_deref()).unwrap_or_default().to_owned())
}

/// Remembers which changes have failed, once ours isn't among them any more: that was along with
/// it, so it says nothing of them.
pub(super) async fn doubt_others(server: &Server, on: Table<'_>) {
    let asked = server.ask_with(&unfinished(), reading(&[], &[on.database, on.name]), None, None).await;
    for [id, reason, _, time] in asked.map(|got| got.rows).unwrap_or_default().iter().map(texts) {
        if !reason.is_empty() {
            server.doubt(on.database, on.name, &id, time);
        }
    }
}

/// Whether the server is changing any piece of the table now.
async fn at_work(server: &Server, on: Table<'_>) -> bool {
    const NOW: &str = "SELECT count() FROM system.merges \
         WHERE database = {p1:String} AND table = {p2:String} AND is_mutation";
    let asked = server.ask_with(NOW, reading(&[], &[on.database, on.name]), None, None).await;
    asked.is_ok_and(|got| number(&got.rows).is_some_and(|pieces| pieces > 0))
}

/// What's said when someone else's change failed along with ours: the server doesn't say which
/// of them it was that couldn't be made.
pub(super) fn one_of_them(on: Table<'_>, why: &str, hint: Option<String>) -> (String, Option<String>) {
    let again = "Commit again to find out which: theirs is waited for first.";
    (
        format!(
            "someone else's change to {} was being made at the same time, and one of them failed: {why}",
            on.name
        ),
        Some(hint.map_or(again.to_owned(), |hint| format!("{again}\n{hint}"))),
    )
}

/// Waits until the server isn't at any piece for a change that was cancelled, of the pieces that
/// are `ours`. Which of them have it isn't settled before: 26.12 drops the piece it's on within a
/// second, but 26.3 goes on to the end of it and keeps it, 10 million rows as well as ten (29 Dec
/// 2026). That's said once it's a moment `since` it was called off: since Stop was pressed.
pub(super) async fn let_go<'a>(
    server: &Server,
    watch: &Watch,
    on: Table<'_>,
    since: Instant,
    ours: impl Fn(&str) -> bool,
    meanwhile: impl Fn() -> BoxFuture<'a, ()>,
) -> Result<(), End> {
    const DOING: &str = "SELECT source_part_names[1], result_part_name FROM system.merges \
         WHERE database = {p1:String} AND table = {p2:String} AND is_mutation";
    // Under the names they had when it was cancelled: someone else's change may come next.
    let mut then: Option<HashSet<String>> = None;
    let mut unheard: Option<Instant> = None;
    let mut wait = SOON;
    let done = loop {
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LATER);
        match server.ask_with(DOING, reading(&[], &[on.database, on.name]), None, None).await {
            Ok(got) => {
                let name = |row: &Row, at: usize| row.get(at).and_then(|v| v.as_deref()).map(str::to_owned);
                let doing = got.rows.iter().filter_map(|row| Some((name(row, 0)?, name(row, 1)?)));
                let made: HashSet<String> = doing.filter(|(of, _)| ours(of)).map(|(_, to)| to).collect();
                if then.get_or_insert_with(|| made.clone()).is_disjoint(&made) {
                    break Ok(());
                }
                unheard = None;
            }
            Err(Trouble::Said(_)) => break Ok(()),
            Err(_) if unheard.get_or_insert_with(Instant::now).elapsed() < UNTIL_BACK => continue,
            Err(_) => break Err(lost()),
        }
        if since.elapsed() >= A_MOMENT {
            watch.waits_for(Some(Pause::Piece));
        }
        meanwhile().await;
    };
    watch.waits_for(None);
    done
}

/// Cancels changes of ours, by their names. The pieces that have them keep them.
pub(super) async fn cancel(server: &Server, on: Table<'_>, ids: &[&str]) -> Result<(), String> {
    let sql = format!("{} SYNC", kill(on, ids));
    match server.ask_with(&sql, With::default(), None, None).await {
        Ok(_) => Ok(()),
        Err(trouble) => {
            let failure = trouble.into_failure();
            Err(format!(
                "It couldn't be cancelled ({}), and holds up every later change until it is: {}",
                failure.hint.unwrap_or(failure.message),
                kill(on, ids)
            ))
        }
    }
}

/// A table by its two names.
#[derive(Clone, Copy)]
pub(super) struct Table<'a> {
    pub database: &'a str,
    pub name: &'a str,
}

/// A change as the server lists it.
struct Change {
    id: String,
    command: String,
    /// Its number in each partition, or in all of them under no name.
    numbers: Vec<(String, u64)>,
}

impl Change {
    fn number(&self, partition: &str) -> Option<u64> {
        let of = |name: &str| self.numbers.iter().find(|(p, _)| p == name).map(|(_, n)| *n);
        of(partition).or_else(|| of(""))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fate {
    Made,
    /// The row was somewhere else by the time the statement looked.
    Missed,
    Unsure,
}

/// A piece of a table by its name: `202612_1_8_2`, and `202612_1_8_2_9` once it has the changes
/// up to the ninth.
#[derive(Debug, PartialEq)]
struct Piece<'a> {
    partition: &'a str,
    from: u64,
    to: u64,
    level: u64,
    version: u64,
}

impl<'a> Piece<'a> {
    fn read(name: &'a str) -> Option<Self> {
        let mut parts = name.split('_');
        let partition = parts.next()?;
        let mut number = || parts.next()?.parse().ok();
        let (from, to, level) = (number()?, number()?, number()?);
        let version = match parts.next() {
            Some(version) => version.parse().ok()?,
            None => 0,
        };
        parts.next().is_none().then_some(Piece { partition, from, to, level, version })
    }

    /// What stays the same as it takes changes.
    fn same(&self) -> (&'a str, u64, u64, u64) {
        (self.partition, self.from, self.to, self.level)
    }
}

/// How many rows the server goes through to change those with these keys: all in the pieces
/// they're in, or that have taken those in since. `None` when it isn't said.
pub(super) async fn passes(
    server: &Server,
    database: &str,
    table: &TableRef,
    rows: &[RowKey],
) -> Result<Option<u64>, Failure> {
    let parts: HashSet<String> = rows.iter().filter_map(|key| Address::of(key)).map(|at| at.part).collect();
    let pieces: Vec<Piece> = parts.iter().filter_map(|part| Piece::read(part)).collect();
    if pieces.is_empty() {
        return Ok(None);
    }
    let one = |p: &Piece| format!("({}, {}, {})", D.text_literal(p.partition), p.from, p.to);
    let of_parts = format!(
        "SELECT sum(rows) FROM system.parts WHERE active AND database = {{p1:String}} AND table = {{p2:String}} \
         AND arrayExists(p -> p.1 = partition_id AND min_block_number <= p.2 AND max_block_number >= p.3, \
         [{}])",
        pieces.iter().map(one).collect::<Vec<_>>().join(", ")
    );
    let settings = [LONG[0]];
    match server.ask_with(&of_parts, reading(&settings, &[database, &table.name]), None, None).await {
        Ok(got) => return Ok(number(&got.rows)),
        Err(Trouble::Said(_)) => {}
        Err(other) => return Err(other.into_failure()),
    }
    // Without a right to that list, the pieces that are still there by those names.
    let names: Vec<String> = parts.iter().map(|part| D.text_literal(part)).collect();
    let sql = format!("SELECT count() FROM {} WHERE _part IN ({})", D.qualified(table), names.join(", "));
    match server.ask_with(&sql, reading(&settings, &[]), None, None).await {
        Ok(got) => Ok(number(&got.rows).filter(|rows| *rows > 0)),
        Err(Trouble::Said(_)) => Ok(None),
        Err(other) => Err(other.into_failure()),
    }
}

pub(super) fn number(rows: &[Row]) -> Option<u64> {
    rows.first()?.first()?.as_deref()?.parse().ok()
}

fn key(at: Address) -> RowKey {
    vec![KeyPart::Text(at.part), KeyPart::Text(at.offset)]
}

/// Whether a row is as it was seen, in every cell that's known.
fn same(row: &Changed, there: &Row) -> bool {
    row.was.iter().zip(there.iter()).all(|(was, now)| match was {
        Some(was) => was.as_deref() == now.as_deref(),
        None => true,
    })
}

/// Whether a row still has what it had wherever it was to be changed. In the rest of it someone
/// else's change can have come since.
fn unmade(row: &Changed, there: &Row) -> bool {
    let was = |at: usize| Some((row.was.get(at)?.as_ref()?.as_deref(), there.get(at)?.as_deref()));
    match row.to.iter().flatten().map(|(at, _)| was(*at)).collect::<Option<Vec<_>>>() {
        Some(cells) if !cells.is_empty() => cells.iter().all(|(was, now)| was == now),
        _ => same(row, there),
    }
}

fn not_as_seen(row: &Changed) -> End {
    End::Because {
        why: format!("{} is no longer as you see it. Reload the table to see what it is now", row.name),
        hint: None,
    }
}

fn takes_null(t: &str) -> bool {
    Made::of(t).nullable || ["Variant(", "Dynamic"].iter().any(|kind| unwrapped(t).starts_with(kind))
}

/// `KILL MUTATION WHERE …`: by its table too, as each table counts its own from one.
pub(super) fn kill(on: Table<'_>, ids: &[&str]) -> String {
    let which = match ids {
        [id] => format!("= {}", D.text_literal(id)),
        _ => format!("IN ({})", ids.iter().map(|id| D.text_literal(id)).collect::<Vec<_>>().join(", ")),
    };
    format!(
        "KILL MUTATION WHERE database = {} AND table = {} AND mutation_id {which}",
        D.text_literal(on.database),
        D.text_literal(on.name),
    )
}

pub(super) fn lost() -> End {
    doubt(Failure { broken: true, ..Failure::plain("The server couldn't be reached.") })
}

/// The connection went while a change was being asked for or made.
pub(super) fn doubt(failure: Failure) -> End {
    let how = failure.hint.unwrap_or(failure.message);
    End::Doubt(Failure {
        broken: true,
        ..Failure::new(
            "The connection was lost, and the server may still be making the changes",
            format!("They're still staged. Refresh shows what's in the table now. The error: {how}"),
        )
    })
}

/// Why, and the server's own words where those aren't them.
fn in_short(name: &str, message: String) -> (String, Option<String>) {
    let why = match name {
        "MEMORY_LIMIT_EXCEEDED" => "the server ran out of memory for them",
        "NOT_ENOUGH_SPACE" => "the server has no room left on its disk",
        "TIMEOUT_EXCEEDED" => "the server gave up on them after its time limit",
        _ => return (message, None),
    };
    (why.to_owned(), Some(message))
}

/// The same of a change that failed as it was being made, whose reason still has all its
/// wrapping.
pub(super) fn failed_there(name: &str, reason: &str) -> (String, Option<String>) {
    let said = super::said::Said::read(reason).unwrap_or_else(|| super::said::Said::unread(reason));
    in_short(if said.name.is_empty() { name } else { &said.name }, said.message)
}

/// What became of each change by how many rows are left that are as theirs was.
fn by_count(rows: &[Changed], before: &[u64], after: &[u64]) -> Vec<Fate> {
    let one = |n: usize| {
        // Among those that are the same there's no telling which it was.
        let alike = rows.iter().filter(|row| row.was == rows[n].was).count() as u64;
        match before[n].saturating_sub(after[n]) {
            0 => Fate::Missed,
            made if made >= alike => Fate::Made,
            _ => Fate::Unsure,
        }
    };
    (0..rows.len()).map(one).collect()
}

/// New rows and other changes, counted as the pending bar counts them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Tally {
    pub new: usize,
    pub other: usize,
}

impl Tally {
    /// Of all the edits, or of those that `landed`.
    pub(super) fn of(edits: &[Statement], landed: Option<&[(usize, usize)]>) -> Tally {
        let is = |n: usize, row: usize| landed.is_none_or(|landed| landed.contains(&(n, row)));
        let mut tally = Tally { new: 0, other: 0 };
        for (n, statement) in edits.iter().enumerate() {
            match statement.together.as_deref().map(|what| &what.rows) {
                Some(Rows::New(rows)) => tally.new += (0..rows.len()).filter(|row| is(n, *row)).count(),
                Some(Rows::Old(rows)) => {
                    let counts = rows.iter().enumerate().filter(|(row, _)| is(n, *row));
                    tally.other += counts.map(|(_, row)| row.count()).sum::<usize>();
                }
                None => tally.new += usize::from(is(n, 0)),
            }
        }
        tally
    }

    /// `The new row and 2 of the other 3 changes are saved`, and what's left of them.
    pub(super) fn in_words(self, made: Tally) -> Option<String> {
        let new = match (self.new, made.new) {
            (_, 0) => None,
            (1, _) => Some("The new row".to_owned()),
            (all, made) if all == made => Some(format!("The {all} new rows")),
            (all, made) => Some(format!("{made} of the {all} new rows")),
        };
        match (new, made.other) {
            (None, 0) => None,
            (Some(new), 0) => Some(format!("{new} {} saved", if made.new == 1 { "is" } else { "are" })),
            (None, some) => Some(format!(
                "{some} of the {} changes {} saved",
                self.other,
                if some == 1 { "is" } else { "are" }
            )),
            (Some(new), some) if some == self.other => {
                let other = if some == 1 {
                    "the other change".to_owned()
                } else {
                    format!("the other {some} changes")
                };
                Some(format!("{new} and {other} are saved"))
            }
            (Some(new), some) => {
                Some(format!("{new} and {some} of the other {} changes are saved", self.other))
            }
        }
    }

    pub(super) fn left(self, made: Tally) -> usize {
        self.new + self.other - made.new - made.other
    }

    /// After Stop.
    pub(super) fn stopped(self, made: Tally) -> String {
        let left = self.left(made);
        match self.in_words(made) {
            None => format!(
                "Nothing was saved. {}",
                if left == 1 { "The change is still pending." } else { "The changes are still pending." }
            ),
            Some(saved) if left == 1 => format!("{saved}. The last one is still pending."),
            Some(saved) => format!("{saved}. The other {left} are still pending."),
        }
    }

    /// Before the reason why not the rest.
    pub(super) fn saved(self, made: Tally) -> String {
        let left = self.left(made);
        match self.in_words(made) {
            None => "Nothing was saved".to_owned(),
            Some(saved) if left == 0 => saved,
            Some(saved) if left == 1 => format!("{saved}. The other change isn't"),
            Some(saved) => format!("{saved}. The other {left} changes aren't"),
        }
    }
}
