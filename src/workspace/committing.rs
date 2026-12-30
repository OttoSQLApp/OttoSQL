//! A commit on ClickHouse, whose way of changing rows shows in the window (design/clickhouse-editing.html,
//! picked 2026-12-29). The server goes through millions of rows to change one, so the window says
//! how many before, and how far it is meanwhile, with a way to stop it. There are no transactions,
//! so some of the changes may be saved and the rest not. And the server moves rows about, so a
//! staged change follows its row.
//!
//! What's run is what Preview SQL shows, to the letter. A row that has been moved needs another
//! statement: with the preview open it's shown, and nothing runs until Commit is pressed again.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;
use egui::text::LayoutJob;
use egui::{Frame, Margin, RichText, Ui};

use super::changes::{self, Change, ChangeSet, Line, RowKey, TableSchema};
use super::{Loadable, Msg, Tab, Workspace, drop_button, plural, schema_badge, statement_badge, wrapped};
use crate::db::alter::clickhouse::{On, Several};
use crate::db::alter::{self, Plan, Step};
use crate::db::browse::TableRef;
use crate::db::write::{self, CommitFailure, Pause, Rows, Statement, Toll, Watch};
use crate::grid::thousands;
use crate::theme::{Palette, sans};
use crate::widgets;

/// From how many rows on the pending bar says that the server goes through them. Below it a few
/// changes take about a second.
pub(super) const A_LOT: u64 = 10_000_000;
/// And from how many Commit asks first, on Local and Dev too: some ten seconds, or longer.
pub(super) const ASKED: u64 = 100_000_000;
/// How long the server has to say what a commit takes. It's only told, so nothing waits longer.
const SAID_BY: Duration = Duration::from_secs(3);
/// A commit that's over by then shows no Stop.
const A_MOMENT: Duration = Duration::from_millis(400);
/// How long a commit goes after rows that the server moves from under it. A try takes some 15 ms
/// and changes nothing, but in a table that's filled 200 times a second and tidied up as often, 20
/// weren't enough (29 Dec 2026).
const AFTER_ROWS: Duration = Duration::from_secs(30);

/// The commit under way.
pub(super) struct Run {
    pub watch: Arc<Watch>,
    /// When it was asked for, and how much there was to it then: over all its tries.
    pub since: Instant,
    pub cells: usize,
    pub tables: usize,
    /// What Stop runs, for a column or an index that's only half made by then.
    pub backs: Vec<String>,
    /// What each of its statements makes.
    makes: Vec<(TableRef, Vec<Change>)>,
}

impl Run {
    /// Whether it has gone on long enough to be shown at work.
    fn shows(&self) -> bool {
        self.watch.can_stop() && self.since.elapsed() > A_MOMENT
    }
}

/// What a commit runs, as Preview SQL listed it, for history (QRY-15).
pub(super) struct Kept {
    /// Those that change rows, in the order they run.
    pub rows: Vec<String>,
    pub rest: Vec<String>,
}

impl Kept {
    /// Those that were sent, when it's known that not all of them were.
    /// `tables`: of those for the tables, and with those that put something back, where that's
    /// another matter than what was asked for.
    pub(super) fn ran(self, sent: Option<usize>, tables: Option<&[String]>) -> Option<String> {
        let (mut all, rest) = (self.rows, self.rest);
        match (sent, tables) {
            (Some(sent), _) => all.truncate(sent),
            (None, Some(tables)) => {
                all.extend(tables.iter().map(|sql| format!("{};", sql.trim_end().trim_end_matches(';'))));
            }
            (None, None) => all.extend(rest),
        }
        (!all.is_empty()).then(|| all.join("\n"))
    }
}

/// What a table's changes take of the server, as last heard, and for which rows that was.
struct Told {
    rows: Vec<RowKey>,
    waiting: bool,
    toll: Toll,
}

#[derive(Default)]
pub(super) struct Tolls(HashMap<TableRef, Told>);

impl Tolls {
    pub(super) fn clear(&mut self) {
        self.0.clear();
    }

    fn of(&self, table: &TableRef) -> Option<&Toll> {
        self.0.get(table).map(|told| &told.toll)
    }

    /// Whether the server is still to say it of the rows that change now.
    fn waiting(&self, changes: &ChangeSet) -> bool {
        changes.changed_rows().any(|(table, rows)| {
            self.0.get(table).is_none_or(|told| told.waiting || !told.rows.iter().eq(rows))
        })
    }

    /// How many rows it goes through for all the tables.
    pub(super) fn rows(&self, changes: &ChangeSet) -> Option<u64> {
        changes.changed_rows().filter_map(|(table, _)| self.of(table)?.rows).reduce(u64::saturating_add)
    }

    pub(super) fn heard(&mut self, table: &TableRef, toll: Toll) {
        if let Some(told) = self.0.get_mut(table) {
            told.waiting = false;
            told.toll = toll;
        }
    }
}

impl Workspace {
    /// Asks what the staged changes take, once for each lot of rows.
    pub(super) fn run_tolls(&mut self, ctx: &egui::Context) {
        if !self.session.can().rows_move {
            return;
        }
        let changed: Vec<(&TableRef, Vec<&RowKey>)> = self.changes.changed_rows().collect();
        self.tolls.0.retain(|table, _| changed.iter().any(|(t, _)| *t == table));
        for (table, rows) in changed {
            if let Some(told) = self.tolls.0.get(table)
                && (told.waiting || told.rows.iter().eq(rows.iter().copied()))
            {
                continue;
            }
            let rows: Vec<RowKey> = rows.into_iter().cloned().collect();
            // What was heard of the others stands until this is.
            let toll = self.tolls.of(table).cloned().unwrap_or_default();
            self.tolls.0.insert(table.clone(), Told { rows: rows.clone(), waiting: true, toll });
            let (session, tx, ctx, viewport) =
                (self.session.clone(), self.tx.clone(), ctx.clone(), self.viewport);
            let table = table.clone();
            self.runtime.spawn(async move {
                let asked = tokio::time::timeout(SAID_BY, write::toll(&session, &table, &rows)).await;
                let toll = asked.ok().and_then(Result::ok).unwrap_or_default();
                let _ = tx.send(Msg::Toll { table, toll });
                ctx.request_repaint_of(viewport);
            });
        }
    }

    /// Whether Commit has to ask first for how much work it is. `None` while that isn't known.
    pub(super) fn is_a_lot(&self) -> Option<bool> {
        if !self.session.can().rows_move {
            return Some(false);
        }
        let known = !self.tolls.waiting(&self.changes);
        known.then(|| self.work().is_some_and(|rows| rows >= ASKED))
    }

    /// How many rows the server goes through for all that's staged: to find the rows that change,
    /// and to write a table's anew.
    fn work(&self) -> Option<u64> {
        let tables = self.rewritten();
        [self.tolls.rows(&self.changes), tables].into_iter().flatten().reduce(u64::saturating_add)
    }

    /// How many it goes through to change tables: all of a table's, once for each statement that
    /// has it do so.
    fn rewritten(&self) -> Option<u64> {
        if !self.session.can().rows_move {
            return None;
        }
        let of = |t: TableSchema| {
            let steps = &t.plan.as_ref().ok()?.steps;
            let slow = steps.iter().filter(|s| s.several.as_ref().is_some_and(Several::goes_through_rows));
            let slow = slow.count() as u64;
            (slow > 0).then(|| self.rows_in(&t.table).map(|rows| rows.saturating_mul(slow)))?
        };
        let schema = self.changes.schema(self.session.dialect(), self.session.can());
        schema.into_iter().filter_map(of).reduce(u64::saturating_add)
    }

    /// How many rows a table has, as the list of them says.
    fn rows_in(&self, table: &TableRef) -> Option<u64> {
        self.table_info(table)?.estimated_rows
    }

    /// A commit of what's staged now, whose statements these are.
    pub(super) fn run_of(&mut self, statements: &[changes::TableStatements]) -> Run {
        let each = |table: &changes::TableStatements| {
            table.changes.iter().map(|makes| (table.table.clone(), makes.clone())).collect::<Vec<_>>()
        };
        let makes = statements.iter().flat_map(each).collect();
        let watch = Arc::new(Watch::default());
        match self.run.take() {
            // Going after rows that had been moved.
            Some(before) => Run { watch, makes, ..before },
            None => {
                let (cells, tables) = (self.changes.count(), self.changes.tables());
                Run { watch, since: Instant::now(), cells, tables, backs: Vec::new(), makes }
            }
        }
    }

    /// Has every change that `failed` says is saved not staged any more, and those whose rows are
    /// somewhere else now follow them. True when it can go straight on: nothing else was the
    /// matter, and nobody's looking at the SQL that would change.
    pub(super) fn rows_told(&mut self, run: &Run, failed: &CommitFailure, ctx: &egui::Context) -> bool {
        let of = |(n, row): (usize, usize)| {
            let (table, makes) = run.makes.get(n)?;
            Some((table.clone(), makes.get(row)?.clone()))
        };
        let landed: Vec<(TableRef, Change)> = failed.rows_landed.iter().filter_map(|at| of(*at)).collect();
        let moved: Vec<(TableRef, Change, RowKey)> = failed
            .moved
            .iter()
            .filter_map(|(at, to)| of(*at).map(|(table, change)| (table, change, to.clone())))
            .collect();
        for (table, change, to) in &moved {
            self.changes.moved(table, change, to);
        }
        // The rows on screen are as they were before.
        let mut stale: Vec<&TableRef> =
            landed.iter().map(|(table, _)| table).chain(moved.iter().map(|(table, ..)| table)).collect();
        stale.dedup();
        let counts = landed.iter().any(|(_, change)| !matches!(change, Change::Edited(_)));
        for (table, change) in &landed {
            self.changes.drop_change(table, change);
        }
        for table in &stale {
            self.changes.forget_places(table);
            for tab in &mut self.tabs {
                if let Tab::Table(open) = tab
                    && &&open.info.table == table
                {
                    open.forget_rows();
                }
            }
        }
        if !landed.is_empty() {
            // What's saved can't be undone by staging less.
            self.history.clear();
            self.counts.clear();
        }
        if counts {
            self.recount_open_tables(ctx);
        }
        if moved.is_empty() || self.show_sql {
            return false;
        }
        // It asks for a look at the SQL after that.
        self.show_sql = run.since.elapsed() >= AFTER_ROWS;
        !self.show_sql
    }

    /// Where the rows of a table are now, as its tabs have them: the changes to one that has been
    /// moved go along.
    pub(super) fn follow_rows(&mut self, table: &TableRef) {
        let can = self.session.can();
        if !can.rows_move || self.changes.count_in(table) == 0 || self.committing {
            return;
        }
        let d = self.session.dialect();
        for tab in &self.tabs {
            if let Tab::Table(open) = tab
                && &open.info.table == table
                && let Loadable::Ready(shape) = &open.shape
            {
                let pages: Vec<_> = open.cache.ready().collect();
                self.changes.follow(table, shape, d, &pages);
            }
        }
    }

    /// Whether nothing can be staged or taken back just now, as a commit is making what's staged;
    /// says so if it is.
    pub(super) fn is_committing(&mut self) -> bool {
        if self.committing {
            self.notify("Committing; editing resumes when it's done.");
        }
        self.committing
    }

    /// The pending bar's buttons while a commit goes on that takes its time: how far it is, and
    /// Stop. False when it's nothing to look at yet.
    pub(super) fn running_buttons(&mut self, ui: &mut Ui, p: &Palette) -> bool {
        let Some(run) = self.run.as_ref().filter(|_| self.committing) else { return false };
        // Looked at again while it's on, as nothing's sent of it meanwhile.
        ui.ctx().request_repaint_after(Duration::from_millis(100));
        if !run.shows() {
            return false;
        }
        let far = match run.watch.percent() {
            Some(percent) => format!("Committing… {percent}%"),
            None => "Committing…".to_owned(),
        };
        widgets::button(ui, p, widgets::Kind::Primary, &far, false);
        let stopped = run.watch.was_stopped();
        let word = if stopped { "Stopping…" } else { "Stop" };
        let stop = widgets::button(ui, p, widgets::Kind::Outline, word, !stopped).on_hover_ui(|ui| {
            ui.set_max_width(420.0);
            let mut said = "What's saved by then stays saved.".to_owned();
            if !run.backs.is_empty() {
                said.push_str(" What's only half made is put back:");
            }
            ui.add(egui::Label::new(said).wrap());
            for sql in &run.backs {
                let sql = RichText::new(format!("{sql};")).font(crate::theme::mono(11.5));
                ui.add(egui::Label::new(sql).wrap());
            }
        });
        if stop.clicked() {
            run.watch.stop();
        }
        true
    }

    /// What's said beside the count of pending changes: how much work they are, when it's a lot,
    /// and what a commit is waiting for.
    pub(super) fn work_words(&self) -> Option<String> {
        if self.committing {
            let (watch, who) = (&self.run.as_ref().filter(|run| run.shows())?.watch, self.session.server());
            let stopped = watch.was_stopped();
            return Some(match watch.pause()? {
                Pause::Merge if !stopped => format!("· {who} is merging that part of the table first"),
                Pause::Earlier if !stopped => format!("· {who} is still at an earlier change to the table"),
                Pause::Merge | Pause::Earlier => return None,
                Pause::Piece => format!("· {who} has to finish the part of the table it's on"),
                Pause::Back => format!("· {who} is putting the rows back as they were"),
            });
        }
        let rows = self.work().filter(|rows| *rows >= A_LOT)?;
        Some(format!("· the server goes through {} rows", thousands(rows)))
    }

    /// What Commit's question says where there are no transactions, and `what` happens to tables:
    /// "deleting users".
    pub(super) fn unprotected(&self, what: &[String]) -> String {
        let (new, other) = self.changes.new_and_other();
        let said = unprotected(new, other, self.work());
        if what.is_empty() {
            return said;
        }
        let (count, tables) = (self.changes.count(), self.changes.tables());
        let what = super::table_menu::list(what);
        format!("{} in {} will be made, {what}.\n\n{said}", plural(count, "change"), plural(tables, "table"))
    }

    /// A table's changes that one statement makes, in Preview SQL: each in words with its ×, then
    /// the statement. Returns the one whose × was clicked.
    pub(super) fn made_together(
        &self,
        ui: &mut Ui,
        p: &Palette,
        table: &TableRef,
        step: &Step,
        font: &egui::FontId,
    ) -> Option<alter::Change> {
        let several = step.several.as_ref()?;
        let mut taken_back = None;
        for made in &several.makes {
            let row = ui.horizontal_top(|ui| {
                schema_badge(ui, p, made.badge);
                let width = (ui.available_width() - 30.0).max(120.0);
                let mut job = LayoutJob::default();
                for (text, new) in &made.words {
                    let color = if *new { p.accent } else { p.fg };
                    let mut format = egui::TextFormat { font_id: font.clone(), color, ..Default::default() };
                    if *new {
                        format.background = p.accent_tint;
                    }
                    job.append(text, 0.0, format);
                }
                ui.add(egui::Label::new(wrapped(ui, job, width)).selectable(true));
                drop_button(ui, p).clicked()
            });
            if row.inner {
                taken_back = Some(made.change.clone());
            }
        }
        let rows = several.goes_through_rows().then(|| self.rows_in(table)).flatten();
        one_statement(ui, p, several.makes.len(), rows);
        let width = ui.available_width().max(120.0);
        let job = crate::editor::highlight(&step.preview, p, self.session.dialect(), font);
        ui.add(egui::Label::new(wrapped(ui, job, width)).selectable(true));
        ui.add_space(4.0);
        taken_back
    }

    /// A table's changes in Preview SQL where one statement makes many (3A in the design): each in
    /// words with its ×, then the statement. Returns the one whose × was clicked: its column too,
    /// for a cell.
    pub(super) fn together_preview(
        &self,
        ui: &mut Ui,
        p: &Palette,
        table: &changes::TableStatements,
        font: &egui::FontId,
    ) -> Option<(Change, Option<usize>)> {
        let dialect = self.session.dialect();
        let mut dropped = None;
        let toll = self.tolls.of(&table.table);
        let changes_rows =
            |s: &Statement| s.together.as_deref().is_some_and(|t| matches!(t.rows, Rows::Old(_)));
        if let Some(toll) = toll.filter(|t| !t.copied_to.is_empty())
            && table.statements.iter().any(changes_rows)
        {
            let (copies, it) = if toll.copied_to.len() == 1 { ("copies", "It") } else { ("copy", "They") };
            let views = super::table_menu::list(&toll.copied_to);
            let text = format!(
                "{views} {copies} rows as they come in. {it} won't see what you change or delete here."
            );
            Frame::new()
                .fill(p.err_tint)
                .corner_radius(6)
                .inner_margin(Margin::symmetric(10, 5))
                .outer_margin(Margin { left: 0, right: 0, top: 0, bottom: 2 })
                .show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(text).font(sans(12.0)).color(p.err)).wrap());
                });
        }
        let lines = self.changes.lines(&table.table);
        let mut lines = lines.iter().peekable();
        for (statement, makes) in table.statements.iter().zip(&table.changes) {
            let Some(together) = statement.together.as_deref() else { continue };
            if let Rows::New(_) = together.rows {
                for (sql, change) in write::insert_lines(together).iter().zip(makes) {
                    let row = ui.horizontal_top(|ui| {
                        statement_badge(ui, p, change);
                        let width = (ui.available_width() - 30.0).max(120.0);
                        let job = crate::editor::highlight(sql, p, dialect, font);
                        ui.add(egui::Label::new(wrapped(ui, job, width)).selectable(true));
                        drop_button(ui, p).clicked()
                    });
                    if row.inner {
                        dropped = Some((change.clone(), None));
                    }
                }
                continue;
            }
            let mut count = 0;
            for change in makes {
                while let Some(line) = lines.next_if(|line| line.change == *change) {
                    count += 1;
                    if in_words(ui, p, line, font) {
                        dropped = Some((line.change.clone(), line.col));
                    }
                }
            }
            one_statement(ui, p, count, toll.and_then(|toll| toll.rows));
            let width = ui.available_width().max(120.0);
            let job = crate::editor::highlight(&statement.preview, p, dialect, font);
            ui.add(egui::Label::new(wrapped(ui, job, width)).selectable(true));
        }
        dropped
    }
}

/// Over a statement that makes `count` changes, for which the server goes through `rows`.
fn one_statement(ui: &mut Ui, p: &Palette, count: usize, rows: Option<u64>) {
    let makes = match count {
        1 => "The statement that makes it.".to_owned(),
        2 => "One statement makes both.".to_owned(),
        n => format!("One statement makes all {}.", thousands(n as u64)),
    };
    let work = rows.map(|rows| format!(" The server goes through {} for it.", plural_rows(rows)));
    ui.add_space(4.0);
    let text = format!("{makes}{}", work.unwrap_or_default());
    ui.add(egui::Label::new(RichText::new(text).font(sans(12.0)).color(p.muted)).wrap());
}

/// Of a type that changes values, what a stop leaves is said too: it's put back, and they aren't.
/// `lossy` has the changes that are.
pub(super) fn say_what_stays(plan: &mut Plan, lossy: &[alter::Change]) {
    for work in plan.steps.iter_mut().filter_map(|s| s.several.as_mut()).flat_map(|s| &mut s.works) {
        if work.on == On::Type && work.changes.iter().any(|c| lossy.contains(c)) {
            work.then.push_str(", but the values it had changed by then stay changed");
        }
    }
}

fn plural_rows(rows: u64) -> String {
    if rows == 1 { "1 row".to_owned() } else { format!("{} rows", thousands(rows)) }
}

/// A change in words, with its ×; whether that was clicked.
fn in_words(ui: &mut Ui, p: &Palette, line: &Line, font: &egui::FontId) -> bool {
    let row = ui.horizontal_top(|ui| {
        statement_badge(ui, p, &line.change);
        let width = (ui.available_width() - 30.0).max(120.0);
        let mut job = LayoutJob::default();
        let format = |color| egui::TextFormat { font_id: font.clone(), color, ..Default::default() };
        job.append(&line.text, 0.0, format(p.fg));
        if let Some(to) = &line.to {
            job.append(" → ", 0.0, format(p.muted));
            let changed = egui::TextFormat { background: p.accent_tint, ..format(p.accent) };
            job.append(to, 0.0, changed);
        }
        if !line.about.is_empty() {
            job.append(&format!(" · {}", line.about), 0.0, format(p.muted));
        }
        job.wrap.max_width = width;
        ui.add(egui::Label::new(wrapped(ui, job, width)).selectable(true));
        drop_button(ui, p).clicked()
    });
    row.inner
}

/// What Commit's question says of `new` rows and `other` changes that aren't made all together or
/// not at all, for which the server goes through `rows`.
fn unprotected(new: usize, other: usize, rows: Option<u64>) -> String {
    let mut said = Vec::new();
    if let Some(rows) = rows.filter(|rows| other > 0 && *rows >= A_LOT) {
        let them = match (new, other) {
            (0, 1) => "it",
            (_, 1) => "one of them",
            _ => "them",
        };
        let long = if rows >= ASKED { ", which can take a while" } else { "" };
        said.push(format!("To make {them}, the server goes through {} rows{long}.", thousands(rows)));
    }
    said.push(match (new, other) {
        (new, 0) => format!("{} will be written.", plural(new, "new row")),
        (0, _) => "ClickHouse has no transactions. If it fails partway, some changes may already be saved."
            .to_owned(),
        (new, other) => {
            let (rows, stay) = if new == 1 {
                ("The new row is".to_owned(), "the row stays")
            } else {
                (format!("The {new} new rows are"), "the rows stay")
            };
            let (rest, fail) = if other == 1 {
                ("other change".to_owned(), "that fails")
            } else {
                (format!("other {other} changes"), "those fail")
            };
            format!("ClickHouse has no transactions. {rows} saved first, then the {rest}. If {fail}, {stay}.")
        }
    });
    said.join("\n\n")
}

/// What the pending bar says of a commit that failed.
pub(super) fn said_of(failed: &CommitFailure) -> String {
    let message = &failed.failure.message;
    if failed.in_doubt {
        format!("{message}. Check before committing again.")
    } else if failed.told {
        message.clone()
    } else {
        format!("Commit failed: {message}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_says_what_s_saved_first_and_how_much_work_it_is() {
        let none = "ClickHouse has no transactions. If it fails partway, some changes may already be saved.";
        for (new, other, rows, says) in [
            (1, 0, None, "1 new row will be written."),
            // New rows go through no others.
            (2, 0, Some(ASKED), "2 new rows will be written."),
            (0, 1, None, none),
            (0, 3, Some(A_LOT - 1), none),
            (
                1,
                1,
                None,
                "ClickHouse has no transactions. The new row is saved first, then the other change. If that \
                 fails, the row stays.",
            ),
            (
                2,
                3,
                None,
                "ClickHouse has no transactions. The 2 new rows are saved first, then the other 3 changes. If \
                 those fail, the rows stay.",
            ),
        ] {
            assert_eq!(unprotected(new, other, rows), says);
        }
        for (new, other, rows, says) in [
            (0, 1, A_LOT, "To make it, the server goes through 10,000,000 rows."),
            (1, 1, A_LOT, "To make one of them, the server goes through 10,000,000 rows."),
            (0, 2, ASKED, "To make them, the server goes through 100,000,000 rows, which can take a while."),
        ] {
            let said = unprotected(new, other, Some(rows));
            assert_eq!(said.split_once("\n\n").unwrap().0, says);
        }
    }

    /// Of a commit that stopped halfway only what was sent is kept as run.
    #[test]
    fn history_has_what_was_sent() {
        let kept = || Kept { rows: vec!["one;".into(), "two;".into()], rest: vec!["three;".into()] };
        assert_eq!(kept().ran(None, None).as_deref(), Some("one;\ntwo;\nthree;"));
        assert_eq!(kept().ran(Some(0), None), None);
        assert_eq!(kept().ran(Some(1), None).as_deref(), Some("one;"));
        assert_eq!(kept().ran(Some(2), None).as_deref(), Some("one;\ntwo;"));
        // Stopped while a table was changed: what was sent, and what put it back.
        let tables = ["three".to_owned(), "three again;".to_owned()];
        assert_eq!(kept().ran(None, Some(&tables)).as_deref(), Some("one;\ntwo;\nthree;\nthree again;"));
        assert_eq!(kept().ran(None, Some(&[])).as_deref(), Some("one;\ntwo;"));
    }

    /// Stopping a new type puts the type back, and not the values it had changed: said of the one
    /// that changes some, and of no other.
    #[test]
    fn a_stop_says_which_values_stay_changed() {
        use alter::clickhouse::Work;
        let retyped = |name: &str| alter::Change::Retyped(name.to_owned());
        let work = |on, name: &str, then: &str| Work {
            on,
            name: name.to_owned(),
            changes: vec![retyped(name)],
            back: Vec::new(),
            then: then.to_owned(),
        };
        let works = vec![
            work(On::Type, "price", "price is Float64 again"),
            work(On::Type, "times", "times is Int64 again"),
            work(On::Fill, "price", "the rows not reached read it all the same"),
        ];
        let step = Step {
            badge: alter::Badge::Truncate,
            preview: String::new(),
            run: Vec::new(),
            change: None,
            aside: None,
            several: Some(Several { works, ..Default::default() }),
        };
        let mut plan = Plan { steps: vec![step], rebuild: false };
        say_what_stays(&mut plan, &[retyped("price")]);
        let said: Vec<&str> =
            plan.steps[0].several.as_ref().unwrap().works.iter().map(|w| w.then.as_str()).collect();
        assert_eq!(
            said,
            [
                "price is Float64 again, but the values it had changed by then stay changed",
                "times is Int64 again",
                "the rows not reached read it all the same",
            ]
        );
    }

    /// What a commit takes is asked again when other rows change, and not for each edit in one.
    #[test]
    fn the_work_is_known_for_the_rows_it_was_asked_of() {
        let table = TableRef { schema: None, name: "t".into(), is_view: false };
        let toll = |rows| Toll { rows: Some(rows), copied_to: Vec::new() };
        let mut tolls = Tolls::default();
        assert!(!tolls.waiting(&ChangeSet::default()), "there's nothing to know");
        tolls.0.insert(table.clone(), Told { rows: Vec::new(), waiting: true, toll: toll(5) });
        assert_eq!(tolls.of(&table).unwrap().rows, Some(5), "the last that was heard stands");
        tolls.heard(&table, toll(7));
        assert_eq!(tolls.of(&table).unwrap().rows, Some(7));
        assert!(!tolls.0[&table].waiting);
        tolls.clear();
        assert!(tolls.of(&table).is_none());
    }

    #[test]
    fn why_it_stopped_is_said_in_its_own_words() {
        let failure = || crate::db::Failure::plain("Stopped. Nothing was saved");
        let failed = CommitFailure::from(failure());
        assert_eq!(said_of(&failed), "Commit failed: Stopped. Nothing was saved");
        assert_eq!(said_of(&CommitFailure { told: true, ..failure().into() }), "Stopped. Nothing was saved");
        let doubt = CommitFailure { in_doubt: true, ..failure().into() };
        assert_eq!(said_of(&doubt), "Stopped. Nothing was saved. Check before committing again.");
    }
}
