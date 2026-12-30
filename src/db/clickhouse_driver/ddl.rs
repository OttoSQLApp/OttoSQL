//! Making and changing tables, and what the server goes on with once it has answered
//! (reports/ClickHouse.md, "Changing tables").
//!
//! A table is changed at once: a new column is there, and one with another type reads as that. The
//! rows are rewritten after, a piece of the table at a time, and the server's list of changes says
//! how far that is. It's followed there while the statement is still being asked for too, as some
//! versions don't answer before it's done.
//!
//! Stop cancels that work, and so does a failure, which the server would try again and again and
//! hold up every later change with. Each piece that's done by then stays as it is, so the change is
//! undone by another statement of its own. A statement that renames or deletes a column is never
//! cancelled: the pieces it hasn't come to would be read wrong from then on. The planner puts those
//! in one of their own ([`crate::db::alter::clickhouse`]), and they're over in a moment.

use std::collections::HashSet;
use std::pin::pin;
use std::time::Instant;

use super::catalog::{database_of, unquoted};
use super::commit::{
    Behind, End, FAILED, LATER, LONG, SOON, Table, Tally, UNTIL_BACK, cancel, doubt, doubt_others, earlier,
    failed_there, kill, let_go, lost, number, one_of_them,
};
use super::reading;
use super::said::{Said, Trouble};
use super::server::{Server, With};
use crate::db::Failure;
use crate::db::alter::Change;
use crate::db::alter::clickhouse::{On, Work};
use crate::db::browse::Row;
use crate::db::dialect::Dialect;
use crate::db::write::{CommitFailure, Follow, Pause, SchemaRan, SchemaRun, Statement, Watch, unanswered};

pub(super) struct Tables<'a> {
    server: &'a Server,
    runs: &'a [SchemaRun],
    watch: &'a Watch,
    /// The changes to rows that are in before any of these.
    rows: Tally,
    /// Whether the server's lists of changes and pieces can be read.
    rights: bool,
    /// Per table, how many of its statements were taken.
    landed: Vec<usize>,
    /// How many changes those make.
    made: usize,
    undone: Vec<(usize, Change)>,
    sent: Vec<String>,
    /// Those of them that put something back.
    backs: Vec<String>,
    /// Whether any of these waits behind someone else's change that fails.
    behind: bool,
}

/// What a statement's work came to, where that isn't all of it.
enum Halt {
    /// Nothing of it was made, or nobody knows.
    Not(End),
    /// These of its works aren't done, and the server is at none of them any more.
    Left { works: Vec<usize>, why: Why },
    /// It goes on, or can't be called off.
    Stays { why: String, hint: Option<String> },
}

/// Why something was called off.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Why {
    Stopped,
    /// A sentence without its full stop, and the server's own words where those aren't them.
    Failed(String, Option<String>),
}

/// A change as the server lists it.
struct Listed {
    id: String,
    command: String,
    done: bool,
    killed: bool,
    /// Why it failed the last time it was tried, and what kind of error that is.
    reason: String,
    code: String,
    /// Its number in each partition, or in all of them under no name.
    numbers: Vec<(String, u64)>,
}

/// How much of the commit's work a statement's is, in rows.
#[derive(Clone, Copy)]
struct Share {
    before: u64,
    own: u64,
    all: u64,
}

impl<'a> Tables<'a> {
    /// Finds out before anything's sent, the rows' own changes too, whether any of the tables is
    /// held up by a change that failed.
    pub(super) async fn new(
        server: &'a Server,
        edits: &[Statement],
        runs: &'a [SchemaRun],
        watch: &'a Watch,
    ) -> Result<Self, CommitFailure> {
        let mut tables = Tables {
            server,
            runs,
            watch,
            rows: Tally::of(edits, None),
            rights: true,
            landed: vec![0; runs.len()],
            made: 0,
            undone: Vec::new(),
            sent: Vec::new(),
            backs: Vec::new(),
            behind: false,
        };
        let followed: Vec<&Follow> = runs.iter().filter_map(|run| run.follow.as_ref()).collect();
        for follow in followed {
            match earlier(server, watch, tables.table(follow), Behind::All).await.map_err(End::first) {
                Ok(rights) => tables.rights &= rights.is_some(),
                Err(End::Said { message, hint }) => {
                    return Err(CommitFailure {
                        told: true,
                        ..Failure { hint, ..Failure::plain(message) }.into()
                    });
                }
                Err(End::Broke(failure) | End::Doubt(failure)) => return Err(failure.into()),
                Err(End::Because { why, .. }) => return Err(Failure::plain(why).into()),
                Err(End::Stopped | End::Moved(_)) => {}
            }
        }
        Ok(tables)
    }

    /// How many changes to tables there are.
    pub(super) fn count(&self) -> usize {
        self.runs.iter().map(|run| run.follow.as_ref().map_or(1, |f| f.makes.iter().sum())).sum()
    }

    pub(super) async fn commit(mut self) -> Result<(), CommitFailure> {
        self.watch.starts_over();
        let end = self.all().await;
        self.watch.hears_stop(false);
        self.watch.waits_for(None);
        end.map_err(|end| self.failed(end))
    }

    async fn all(&mut self) -> Result<(), Ended> {
        let mut shares = self.shares().await.into_iter();
        for (at, run) in self.runs.iter().enumerate() {
            for (n, sql) in run.statements.iter().enumerate() {
                // Not between a table's rename and its views'.
                if self.watch.was_stopped() && (n == 0 || run.follow.is_some()) {
                    return Err(Ended::Not(End::Stopped));
                }
                match &run.follow {
                    Some(follow) => {
                        let on = self.table(follow);
                        let (works, makes) = (&follow.works[n][..], follow.makes[n]);
                        let share = (!works.is_empty()).then(|| shares.next()).flatten();
                        self.change(at, sql, works, makes, on, share).await?;
                    }
                    None => {
                        self.sent.push(sql.clone());
                        if let Err(trouble) = self.ask(sql, true).await {
                            let end = refused(trouble);
                            return Err(if n == 0 { Ended::Not(end) } else { Ended::Partly { at, end } });
                        }
                        self.landed[at] += 1;
                        // Making a table, or renaming one, is one change however it's written.
                        self.made += usize::from(n + 1 == run.statements.len());
                    }
                }
            }
        }
        Ok(())
    }

    fn table<'b>(&self, follow: &'b Follow) -> Table<'b>
    where
        'a: 'b,
    {
        Table { database: database_of(self.server, &follow.table), name: &follow.table.name }
    }

    /// How many rows each statement that's slow goes through, of those of them all.
    async fn shares(&self) -> Vec<Share> {
        const ROWS: &str = "SELECT sum(rows) FROM system.parts \
             WHERE active AND database = {p1:String} AND table = {p2:String}";
        let mut shares = Vec::new();
        if !self.rights {
            return shares;
        }
        let followed: Vec<&Follow> = self.runs.iter().filter_map(|run| run.follow.as_ref()).collect();
        for follow in followed {
            let slow = follow.works.iter().filter(|works| !works.is_empty()).count();
            if slow == 0 {
                continue;
            }
            let on = self.table(follow);
            let asked = self.server.ask_with(ROWS, reading(&[], &[on.database, on.name]), None, None).await;
            let own = asked.ok().and_then(|got| number(&got.rows)).unwrap_or(0);
            shares.extend(std::iter::repeat_n(Share { before: 0, own, all: 0 }, slow));
        }
        let all = shares.iter().map(|share| share.own).sum();
        let mut before = 0;
        for share in &mut shares {
            (share.before, share.all) = (before, all);
            before += share.own;
        }
        shares
    }

    // ---- One statement ----

    async fn change(
        &mut self,
        at: usize,
        sql: &str,
        works: &[Work],
        makes: usize,
        on: Table<'_>,
        share: Option<Share>,
    ) -> Result<(), Ended> {
        if self.rights {
            // This one would wait behind them, on some versions without an answer.
            earlier(self.server, self.watch, on, Behind::All).await.map_err(Ended::Not)?;
        }
        self.sent.push(sql.to_owned());
        let done = if works.is_empty() || !self.rights {
            self.wait(sql, works.is_empty(), on).await.map(|()| true)
        } else {
            self.follow(sql, works, on, false, share).await
        };
        match done {
            Ok(_) => {}
            Err(Halt::Not(end)) => return Err(Ended::Not(end)),
            Err(Halt::Stays { why, hint }) => {
                self.landed[at] += 1;
                self.made += makes;
                return Err(Ended::Stays { why, hint });
            }
            Err(Halt::Left { works: left, why }) => {
                self.landed[at] += 1;
                self.made += makes;
                let mut thens = Vec::new();
                let mut undone = 0;
                // The last first: an index before the column it's on.
                for work in left.into_iter().rev().map(|n| &works[n]) {
                    if let Err((left, end)) = self.put_back(work, on).await {
                        let not = NotBack { why, name: work.name.clone(), left, end };
                        return Err(Ended::NotBack(Box::new(not)));
                    }
                    if !work.back.is_empty() {
                        undone += work.changes.len();
                        self.made -= work.changes.len();
                        self.undone.extend(work.changes.iter().map(|change| (at, change.clone())));
                    }
                    thens.push((work.then.clone(), !work.back.is_empty()));
                }
                thens.reverse();
                let held = self.caught_up(on).await;
                return Err(Ended::Left { why, thens, undone, held });
            }
        }
        self.landed[at] += 1;
        self.made += makes;
        Ok(())
    }

    /// Runs what undoes a piece of work. Those that are left to run when it can't be, and why.
    async fn put_back(&mut self, work: &Work, on: Table<'_>) -> Result<(), (Vec<String>, End)> {
        if work.back.is_empty() {
            return Ok(());
        }
        self.watch.waits_for(Some(Pause::Back));
        for (n, sql) in work.back.iter().enumerate() {
            self.sent.push(sql.clone());
            self.backs.push(sql.clone());
            let end = match self.follow(sql, std::slice::from_ref(work), on, true, None).await {
                Ok(over) => {
                    self.behind |= !over;
                    continue;
                }
                Err(Halt::Not(end)) => end,
                Err(Halt::Stays { why, hint }) => End::Because { why, hint },
                Err(Halt::Left { why: Why::Failed(why, hint), .. }) => End::Because { why, hint },
                // It isn't listened to.
                Err(Halt::Left { why: Why::Stopped, .. }) => End::Stopped,
            };
            self.watch.waits_for(None);
            return Err((work.back[n..].to_vec(), end));
        }
        self.watch.waits_for(None);
        Ok(())
    }

    /// Waits for what puts ours back where it was left behind someone else's change. While a
    /// column is half changed theirs can fail for that alone: they read it as what it was to be. So
    /// it's all asked for first, and then theirs goes on, and ours behind it (30 Dec 2026). If it
    /// doesn't, that's what is said.
    async fn caught_up(&mut self, on: Table<'_>) -> Option<String> {
        if !std::mem::take(&mut self.behind) {
            return None;
        }
        self.watch.waits_for(Some(Pause::Back));
        // What was begun before still fails.
        let_go(self.server, self.watch, on, Instant::now(), |_| true, || Box::pin(async {})).await.ok()?;
        doubt_others(self.server, on).await;
        self.watch.waits_for(Some(Pause::Back));
        let done = earlier(self.server, self.watch, on, Behind::Back).await.map_err(End::first);
        self.watch.waits_for(None);
        match done {
            Err(End::Said { message, .. }) => Some(message),
            _ => None,
        }
    }

    async fn ask(&self, sql: &str, waits: bool) -> Result<(), Trouble> {
        let sync = if waits { "1" } else { "0" };
        let settings = [LONG[0], LONG[1], LONG[2], ("alter_sync", sync), ("mutations_sync", sync)];
        let with = With { settings: &settings, ..With::default() };
        self.server.ask_with(sql, with, Some(0), None).await.map(drop)
    }

    /// Runs it and waits until it's over: one that's quick, or for a login that can't be told how
    /// far it is.
    async fn wait(&self, sql: &str, quick: bool, on: Table<'_>) -> Result<(), Halt> {
        self.watch.hears_stop(!quick);
        let asked = tokio::select! {
            asked = self.ask(sql, true) => Some(asked),
            () = self.watch.stopped(), if !quick => None,
        };
        self.watch.hears_stop(false);
        match asked {
            Some(Ok(())) => Ok(()),
            None => Err(Halt::Not(End::Doubt(Failure::new(
                "Stopped waiting, but the server goes on with the changes, as this login can't cancel them",
                "They're still staged. Refresh shows how the table is now.",
            )))),
            // It failed on the rows, and waits there to be tried again.
            Some(Err(Trouble::Said(said))) if waits_there(&said.message) => {
                let id = said.message.split_once("mutation '").and_then(|(_, rest)| rest.split_once('\''));
                let how = if quick {
                    "The server tries again by itself".to_owned()
                } else {
                    let kill = kill(on, &[id.map_or("…", |(id, _)| id)]);
                    format!("Someone who may cancels it with {kill}")
                };
                Err(Halt::Stays {
                    why: format!(
                        "The server couldn't go through the rows of {}, and holds up every later change until \
                         it has. {how}",
                        on.name
                    ),
                    hint: Some(said.message),
                })
            }
            Some(Err(trouble)) => Err(Halt::Not(refused(trouble))),
        }
    }

    /// Asks for it and follows what it leaves the server to do, its `works`, until that's over.
    /// `back`, for what undoes them, where Stop isn't heard.
    ///
    /// Someone else can ask for a change at the same time, which is theirs to call off: ours are
    /// told by what they do. False when it was left waiting behind theirs.
    async fn follow(
        &self,
        sql: &str,
        works: &[Work],
        on: Table<'_>,
        back: bool,
        share: Option<Share>,
    ) -> Result<bool, Halt> {
        let stops = !back;
        let before: HashSet<String> =
            self.listed(on).await.map_err(Halt::Not)?.into_iter().map(|m| m.id).collect();
        let mut asked = pin!(self.ask(sql, false));
        let mut answer: Option<Result<(), Trouble>> = None;
        let (mut wait, mut unheard, mut quiet) = (SOON, None::<Instant>, 0);
        let done = loop {
            if answer.is_none() {
                tokio::select! {
                    said = &mut asked => answer = Some(said),
                    () = tokio::time::sleep(wait) => {}
                }
            } else {
                tokio::time::sleep(wait).await;
            }
            wait = (wait * 2).min(LATER);
            let all = match self.listed(on).await {
                Ok(all) => all,
                Err(End::Broke(_)) if unheard.get_or_insert_with(Instant::now).elapsed() < UNTIL_BACK => {
                    continue;
                }
                Err(End::Broke(_)) => break Err(Halt::Not(lost())),
                Err(end) => break Err(Halt::Not(end)),
            };
            unheard = None;
            // Several of a statement's changes can have one name, and go together.
            let own = |m: &&Listed| {
                !before.contains(&m.id) && works.iter().any(|work| does(&m.command, work, back))
            };
            let own: HashSet<String> = all.iter().filter(own).map(|m| m.id.clone()).collect();
            let (ours, theirs): (Vec<Listed>, Vec<Listed>) =
                all.into_iter().partition(|m| own.contains(&m.id));
            if ours.is_empty() {
                match answer.take() {
                    None => continue,
                    Some(Ok(())) => break Ok(true),
                    // Asked for or not, there's no sign of it.
                    Some(Err(trouble)) => break Err(Halt::Not(refused(trouble))),
                }
            }
            let going: Vec<&Listed> = ours.iter().filter(|m| !m.done).collect();
            if going.is_empty() {
                // The rest of what it does may be about to be listed, if the connection went.
                quiet += 1;
                match &answer {
                    Some(Ok(())) => break Ok(true),
                    Some(Err(_)) if quiet > 2 => break Ok(true),
                    _ => continue,
                }
            }
            quiet = 0;
            if stops {
                self.watch.hears_stop(true);
            }
            let failed =
                going.iter().find(|m| !m.reason.is_empty()).map(|m| failed_there(&m.code, &m.reason));
            let gone = going.iter().any(|m| m.killed);
            let since = Instant::now();
            let with_theirs = theirs.iter().any(|m| !m.done && !m.killed && !m.reason.is_empty());
            if with_theirs && back {
                break Ok(false);
            }
            let why = match failed {
                Some((why, hint)) if with_theirs => {
                    let (why, hint) = one_of_them(on, &why, hint);
                    Why::Failed(capital(&why), hint)
                }
                Some((why, hint)) => Why::Failed(as_sentence(&why), hint),
                None if gone => Why::Failed("Someone cancelled it on the server".to_owned(), None),
                None if stops && self.watch.was_stopped() => Why::Stopped,
                None => {
                    if let Some(share) = share {
                        self.how_far(&going, share, on).await;
                    }
                    continue;
                }
            };
            let mut ids: Vec<&str> = going.iter().filter(|m| !m.killed).map(|m| m.id.as_str()).collect();
            ids.dedup();
            if !ids.is_empty()
                && let Err(cant) = cancel(self.server, on, &ids).await
            {
                let (why, hint) = match why {
                    Why::Stopped => (cant, None),
                    Why::Failed(why, hint) => (format!("{why}. {cant}"), hint),
                };
                break Err(Halt::Stays { why, hint });
            }
            let since = self.watch.stopped_at().filter(|_| why == Why::Stopped).unwrap_or(since);
            if let Err(end) =
                let_go(self.server, self.watch, on, since, |_| true, || Box::pin(async {})).await
            {
                break Err(Halt::Not(end));
            }
            // One that was done as it was cancelled is done.
            let now = match self.listed(on).await {
                Ok(now) => now,
                Err(end) => break Err(Halt::Not(end)),
            };
            let is_done = |id: &str| now.iter().any(|m| m.id == id && m.done && !m.killed);
            let left: Vec<usize> = (0..works.len())
                .filter(|n| ours.iter().any(|m| !is_done(&m.id) && does(&m.command, &works[*n], back)))
                .collect();
            if left.is_empty() {
                continue;
            }
            break Err(Halt::Left { works: left, why });
        };
        if stops {
            self.watch.hears_stop(false);
        }
        done
    }

    /// Tells how far it is: the rows of the pieces that have the last of its changes, and of those
    /// being done as much as the server says.
    async fn how_far(&self, going: &[&Listed], share: Share, on: Table<'_>) {
        let Some(last) = going.iter().max_by_key(|m| m.numbers.iter().map(|(_, n)| *n).max()) else { return };
        let to_reach = match &last.numbers[..] {
            [] => return,
            [(partition, n)] if partition.is_empty() => n.to_string(),
            each => {
                let names: Vec<String> =
                    each.iter().map(|(p, _)| Dialect::Clickhouse.text_literal(p)).collect();
                let numbers: Vec<String> = each.iter().map(|(_, n)| n.to_string()).collect();
                format!("transform(partition_id, [{}], [{}], 0)", names.join(", "), numbers.join(", "))
            }
        };
        let sql = format!(
            "WITH (SELECT groupArray((source_part_names[1], progress)) FROM system.merges \
               WHERE database = {{p1:String}} AND table = {{p2:String}} AND is_mutation) AS doing \
             SELECT toUInt64(sumIf(rows * (1 - least(1, arraySum(d -> if(d.1 = name, d.2, 0), doing))), \
               data_version < {to_reach})), sum(rows) FROM system.parts \
             WHERE active AND database = {{p1:String}} AND table = {{p2:String}}"
        );
        let asked =
            self.server.ask_with(&sql, reading(&[LONG[0]], &[on.database, on.name]), None, None).await;
        let Ok(got) = asked else { return };
        let cell = |at: usize| got.rows.first()?.get(at)?.as_deref()?.parse::<f64>().ok();
        let (Some(left), Some(all)) = (cell(0), cell(1)) else { return };
        if all <= 0.0 || share.all == 0 {
            return;
        }
        let own = share.own as f64 * (1.0 - left / all).clamp(0.0, 1.0);
        let percent = (100.0 * (share.before as f64 + own) / share.all as f64).clamp(0.0, 99.0) as u8;
        // Never back.
        self.watch.reached(self.watch.percent().unwrap_or(0).max(percent));
    }

    /// The table's changes, the oldest first.
    async fn listed(&self, on: Table<'_>) -> Result<Vec<Listed>, End> {
        let listed = format!(
            "SELECT mutation_id, command, is_done, is_killed, {FAILED}, \
                    latest_fail_error_code_name, toJSONString(block_numbers.partition_id), \
                    toJSONString(arrayMap(n -> toString(n), block_numbers.number)) FROM system.mutations \
             WHERE database = {{p1:String}} AND table = {{p2:String}} ORDER BY create_time, mutation_id"
        );
        let asked = self.server.ask_with(&listed, reading(&[], &[on.database, on.name]), None, None).await;
        let one = |row: Row| {
            let mut row = row.into_vec().into_iter().map(|v| v.map(String::from).unwrap_or_default());
            let mut next = || row.next().unwrap_or_default();
            let (id, command) = (next(), next());
            let (done, killed) = (next() == "1", next() == "1");
            let (reason, code) = (next(), next());
            let list = |json: String| serde_json::from_str::<Vec<String>>(&json).unwrap_or_default();
            let (partitions, numbers) = (list(next()), list(next()));
            let numbers =
                partitions.into_iter().zip(numbers.iter().map(|n| n.parse().unwrap_or(0))).collect();
            Listed { id, command, done, killed, reason, code, numbers }
        };
        Ok(asked.map_err(End::asking)?.rows.into_iter().map(one).collect())
    }

    // ---- What's said ----

    fn failed(self, ended: Ended) -> CommitFailure {
        let all = Tally { other: self.rows.other + self.count(), ..self.rows };
        let made = Tally { other: self.rows.other + self.made, ..self.rows };
        let told = |failure: Failure| CommitFailure { told: true, ..failure.into() };
        let failed = match ended {
            Ended::Not(End::Stopped) => told(Failure::plain(format!("Stopped. {}", all.stopped(made)))),
            Ended::Not(End::Because { why, hint }) => {
                told(Failure { hint, ..Failure::plain(format!("{}: {why}", all.saved(made))) })
            }
            Ended::Not(End::Said { message, hint }) => told(Failure { hint, ..Failure::plain(message) }),
            Ended::Not(End::Doubt(failure)) => CommitFailure { in_doubt: true, ..failure.into() },
            Ended::Not(End::Broke(failure)) => {
                let message = format!("{}: the connection was lost", all.saved(made));
                told(Failure { message, ..failure })
            }
            // Only rows are moved.
            Ended::Not(End::Moved(_)) => told(Failure::plain(all.saved(made))),
            Ended::Partly { at, end } => {
                let (why, hint, doubt) = match end {
                    End::Because { why, hint } | End::Said { message: why, hint } => (why, hint, false),
                    End::Doubt(f) | End::Broke(f) => (f.message, f.hint, true),
                    End::Stopped | End::Moved(_) => (String::new(), None, false),
                };
                let (ran, not) = self.runs[at].statements.split_at(self.landed[at]);
                let saved = all.in_words(made).map(|saved| format!("{saved}. ")).unwrap_or_default();
                let message = format!(
                    "{saved}{} went through, but not {}: {}",
                    ran.join("; "),
                    not.join("; "),
                    ended_with_a_stop(why.trim())
                );
                CommitFailure { in_doubt: doubt, ..told(Failure { hint, ..Failure::plain(message) }) }
            }
            Ended::Stays { why, hint } => told(Failure { hint, ..Failure::plain(ended_with_a_stop(&why)) }),
            Ended::NotBack(not) => {
                let NotBack { why, name, left, end } = *not;
                let (because, hint, doubt) = match end {
                    End::Because { why, hint } | End::Said { message: why, hint } => (why, hint, false),
                    End::Doubt(f) | End::Broke(f) => (f.message, f.hint, true),
                    End::Stopped | End::Moved(_) => (String::new(), None, false),
                };
                let message = format!(
                    "{}. {name} couldn't be put back as it was: {} This does it: {}",
                    why.words(),
                    ended_with_a_stop(because.trim()),
                    left.join("; ")
                );
                CommitFailure { in_doubt: doubt, ..told(Failure { hint, ..Failure::plain(message) }) }
            }
            Ended::Left { why, thens, undone, held } => {
                let message = halted(&why, &thens, undone, all, made);
                let hint = match why {
                    Why::Stopped => None,
                    Why::Failed(_, hint) => hint,
                };
                // Nobody saw these before they ran.
                let ran = (!self.backs.is_empty()).then(|| format!("It ran: {};", self.backs.join("; ")));
                let hint = [held, ran, hint].into_iter().flatten().reduce(|a, b| format!("{a}\n{b}"));
                told(Failure { hint, ..Failure::plain(message) })
            }
        };
        CommitFailure {
            edits_landed: true,
            schema_landed: self.landed,
            schema: Some(Box::new(SchemaRan { sent: self.sent, undone: self.undone })),
            ..failed
        }
    }
}

/// What ended a commit of changes to tables.
enum Ended {
    /// Nothing of the last statement was made, or nobody knows.
    Not(End),
    Stays {
        why: String,
        hint: Option<String>,
    },
    /// The first of the statements that rename or delete a table went through, and not the rest.
    Partly {
        at: usize,
        end: End,
    },
    /// Each thing that isn't done, and whether it was put back; how many changes that undid.
    Left {
        why: Why,
        thens: Vec<(String, bool)>,
        undone: usize,
        /// What still holds up the server's part of that.
        held: Option<String>,
    },
    NotBack(Box<NotBack>),
}

/// Something that was called off couldn't be put back.
struct NotBack {
    why: Why,
    name: String,
    /// What still does it.
    left: Vec<String>,
    end: End,
}

impl Why {
    fn words(&self) -> &str {
        match self {
            Why::Stopped => "Stopped",
            Why::Failed(why, _) => why.trim_end_matches('.'),
        }
    }
}

/// `Stopped. country is String again, and the index isn't there; both are still pending. The other
/// 2 changes are saved.`
fn halted(why: &Why, thens: &[(String, bool)], undone: usize, all: Tally, made: Tally) -> String {
    let of = |back: bool| -> Vec<&str> {
        thens.iter().filter(|(_, was)| *was == back).map(|(then, _)| then.as_str()).collect()
    };
    let (back, stays) = (of(true), of(false));
    let mut said = vec![format!("{}.", why.words())];
    if !back.is_empty() {
        let still = match (back.len(), undone) {
            (_, 0 | 1) => ", and that change is still pending.".to_owned(),
            (1, 2) => "; both its changes are still pending.".to_owned(),
            (1, n) => format!("; its {n} changes are still pending."),
            (_, 2) => "; both are still pending.".to_owned(),
            (_, n) => format!("; all {n} are still pending."),
        };
        said.push(format!("{}{still}", capital(&back.join(", and "))));
    }
    said.extend(stays.iter().map(|then| format!("{}.", capital(then))));
    let left = all.left(made).saturating_sub(undone);
    // Those that were only stopped being written are among them, and just told of.
    let others = (made.new + made.other).saturating_sub(stays.len());
    let are = |n: usize| if n == 1 { "is" } else { "are" };
    match (others, left) {
        (0, 0) => {}
        (1, 0) => said.push("The other change is saved.".to_owned()),
        (n, 0) => said.push(format!("The other {n} changes are saved.")),
        (0, 1) => said.push("The other change is still pending too.".to_owned()),
        (0, n) => said.push(format!("The other {n} changes are still pending too.")),
        (n, left) => said.push(format!(
            "{n} other {} saved; {left} more {} still pending.",
            if n == 1 { "change is" } else { "changes are" },
            are(left)
        )),
    }
    said.join(" ")
}

/// Whether a change the server lists as `command` is this work, or what puts it `back`:
/// `(MODIFY COLUMN `s` LowCardinality(String))`.
fn does(command: &str, work: &Work, back: bool) -> bool {
    let kind = match (work.on, back) {
        (On::Type, _) => "MODIFY COLUMN ",
        (On::Fill, _) => "MATERIALIZE COLUMN ",
        (On::Index, false) => "MATERIALIZE INDEX ",
        (On::Index, true) => "DROP INDEX ",
    };
    let Some(rest) = command.trim_start_matches('(').strip_prefix(kind) else { return false };
    let name = if rest.starts_with(['`', '"']) {
        // To the quote that isn't written twice or after a backslash.
        let quote = rest.as_bytes()[0];
        let (mut at, bytes) = (1, rest.as_bytes());
        while at < bytes.len() {
            match bytes[at] {
                b'\\' => at += 2,
                b if b == quote && bytes.get(at + 1) == Some(&quote) => at += 2,
                b if b == quote => break,
                _ => at += 1,
            }
        }
        unquoted(&rest[..rest.len().min(at + 1)])
    } else {
        rest.split([' ', ')', ',']).next().unwrap_or(rest).to_owned()
    };
    name == work.name
}

/// What came of asking for a statement that wasn't taken.
fn refused(trouble: Trouble) -> End {
    match trouble {
        Trouble::Said(said) => refusal(said),
        trouble @ (Trouble::Lost(_) | Trouble::HungUp | Trouble::Stranger { .. }) => {
            doubt(*unanswered(trouble.into_failure()).failure)
        }
        other => End::Broke(other.into_failure()),
    }
}

/// What the server won't do to a whole table, in words that say what can be done about it.
fn refusal(said: Said) -> End {
    let why = match said.name.as_str() {
        "TABLE_SIZE_EXCEEDS_MAX_DROP_SIZE_LIMIT" => {
            let most = said.message.split_once("_size_to_drop (").and_then(|(_, rest)| rest.split_once(')'));
            let most = most.map_or("the server's limit".to_owned(), |(most, _)| most.to_owned());
            format!(
                "the table is over {most}, and this server doesn't delete tables that big. Whoever runs it can \
                 raise max_table_size_to_drop."
            )
        }
        "NOT_ENOUGH_SPACE" => "the server has no room left on its disk.".to_owned(),
        _ => return End::Because { why: said.message, hint: None },
    };
    End::Because { why, hint: Some(said.message) }
}

/// Whether an error is that of a change that was taken and failed on the rows.
fn waits_there(message: &str) -> bool {
    message.contains("mutation '") || message.contains("KILL MUTATION")
}

fn capital(text: &str) -> String {
    let mut chars = text.chars();
    // A name stays as it's written.
    match chars.next() {
        Some(first) if text.starts_with("the ") || text.starts_with("someone else's ") => {
            first.to_uppercase().chain(chars).collect()
        }
        _ => text.to_owned(),
    }
}

fn as_sentence(why: &str) -> String {
    let why = why.strip_suffix(" for them").unwrap_or(why);
    let mut chars = why.chars();
    match chars.next() {
        Some(first) if why.starts_with("the ") => first.to_uppercase().chain(chars).collect(),
        _ => why.to_owned(),
    }
}

fn ended_with_a_stop(text: &str) -> String {
    let text = text.trim_end_matches('.');
    if text.is_empty() { String::new() } else { format!("{text}.") }
}
