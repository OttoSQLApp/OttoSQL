//! Changes staged in a data window, across any number of tables, until
//! they're committed or discarded: cells edited, rows added, rows deleted,
//! changes to a table's structure (WS-9), and renaming, emptying or
//! deleting a whole table (WS-11). Saved rows are found by their
//! primary key, not their position, so staged changes survive scrolling,
//! reloads and switching between tables. A change set is cheap to clone,
//! which is how undo keeps the ones before.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::db::alter::duckdb::Beside;
use crate::db::alter::{self, Alter, Plan, Probe, Trouble};
use crate::db::browse::{
    Column, Dialect, Fixed, KeyColumn, KeyPart, Row, Shape, TableInfo, TableRef, is_cut,
};
use crate::db::bytes::{Form, Value};
use crate::db::can::Can;
use crate::db::structure::Structure;
use crate::db::tables::TableAction;
use crate::db::write::{self, Assignment, Changed, KeyValue, Rows, Statement, Together};

pub use crate::db::browse::RowKey;

/// A staged cell: what it was when loaded, and what it will become.
#[derive(Clone, Debug, PartialEq)]
pub struct CellEdit {
    pub original: Option<Value>,
    pub value: Option<Value>,
}

/// A new row's cell: left for the database to fill (its default, or the next
/// key), or given a value, which may be NULL.
#[derive(Clone, Debug, PartialEq)]
pub enum NewCell {
    Unset,
    Set(Option<Value>),
}

/// A row added in the grid, not yet in the database.
#[derive(Clone, Debug, PartialEq)]
pub struct NewRow {
    pub id: u64,
    pub cells: Vec<NewCell>,
    /// Columns Commit needs a value in: not nullable, and nothing fills them.
    pub required: Vec<bool>,
}

impl NewRow {
    /// The required columns still left unset, by index.
    pub fn unfilled(&self) -> impl Iterator<Item = usize> + '_ {
        self.cells
            .iter()
            .zip(&self.required)
            .enumerate()
            .filter(|(_, (cell, required))| **required && **cell == NewCell::Unset)
            .map(|(i, _)| i)
    }
}

/// A value in a line of words.
fn brief(value: Option<&str>) -> String {
    const MOST: usize = 40;
    let Some(value) = value else { return "NULL".to_owned() };
    if value.is_empty() {
        return "''".to_owned();
    }
    let line = value.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(MOST) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    }
}

/// Which staged change a statement makes, so the preview can drop just it.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Added(u64),
    Edited(RowKey),
    Deleted(RowKey),
}

/// A changed row as it was read, for a database that keeps no key to find it by again: ClickHouse
/// moves rows, and only what's in one says it's the same.
#[derive(Debug, PartialEq)]
struct Seen {
    /// Its place among the table's rows as they're shown, from 0. `None` once they've been read
    /// again without it.
    place: Option<u64>,
    values: Vec<Option<String>>,
}

/// A change to a row that's there, as ClickHouse's preview has it: in words, as the statement
/// under them makes them all.
pub struct Line {
    pub change: Change,
    /// The column, for a cell; `None` for a row that's deleted.
    pub col: Option<usize>,
    /// `action: cart`, or the row.
    pub text: String,
    /// What the cell becomes.
    pub to: Option<String>,
    /// Which row it's in, or what's in it.
    pub about: String,
}

#[derive(Clone, PartialEq)]
struct TableChanges {
    table: TableRef,
    label: String,
    key: Vec<KeyColumn>,
    columns: Vec<Column>,
    rows: BTreeMap<RowKey, BTreeMap<usize, CellEdit>>,
    /// Newest first, as the grid shows them.
    added: Vec<NewRow>,
    /// Each with its values as loaded, to count what points at it.
    deleted: BTreeMap<RowKey, Vec<Option<String>>>,
    /// The rows edited or deleted as they were read, on ClickHouse.
    seen: BTreeMap<RowKey, Arc<Seen>>,
    /// Whether a DELETE can't take its rows out: see [`Shape::no_delete`].
    no_delete: bool,
    /// Changes to the table's structure.
    alter: Alter,
    /// The structure they were made against, kept with them so the table's
    /// tab can close without losing what they need.
    structure: Option<Arc<Structure>>,
    /// Whether the table has rows, which a new NOT NULL column must fill.
    has_rows: bool,
    /// Renamed, emptied or deleted, after its other changes; numbered in the
    /// order staged, which is the order Commit runs them in.
    action: Option<(u64, TableAction)>,
}

impl TableChanges {
    fn new(table: TableRef, label: String) -> Self {
        TableChanges {
            table,
            label,
            key: Vec::new(),
            columns: Vec::new(),
            rows: BTreeMap::new(),
            added: Vec::new(),
            deleted: BTreeMap::new(),
            seen: BTreeMap::new(),
            no_delete: false,
            alter: Alter::default(),
            structure: None,
            has_rows: true,
            action: None,
        }
    }

    fn is_empty(&self) -> bool {
        self.rows.is_empty()
            && self.added.is_empty()
            && self.deleted.is_empty()
            && self.alter.is_empty()
            && self.action.is_none()
    }

    fn count(&self) -> usize {
        self.rows.values().map(BTreeMap::len).sum::<usize>()
            + self.added.len()
            + self.deleted.len()
            + self.alter.count()
            + usize::from(self.action.is_some())
    }

    fn clear_edits(&mut self) {
        self.rows.clear();
        self.added.clear();
        self.deleted.clear();
        self.seen.clear();
    }

    /// The keys of the rows that are there and change.
    fn keys(&self) -> impl Iterator<Item = &RowKey> {
        self.rows.keys().chain(self.deleted.keys())
    }

    /// What the table is sorted by, as a row has it: `user_id 1042, day 2026-12-01`.
    fn sorted_as(&self, seen: &Seen) -> String {
        let one = |(column, value): (&Column, &Option<String>)| {
            (column.fixed == Some(Fixed::Sorted))
                .then(|| format!("{} {}", column.name, brief(value.as_deref())))
        };
        self.columns.iter().zip(&seen.values).filter_map(one).take(3).collect::<Vec<_>>().join(", ")
    }

    /// The number the grid has beside a row.
    fn number(&self, seen: &Seen) -> Option<u64> {
        seen.place.map(|place| place + 1)
    }

    /// A row as messages call it.
    fn row_name(&self, key: &RowKey) -> String {
        let Some(seen) = self.seen.get(key) else { return "one of the rows".to_owned() };
        match (self.number(seen), self.sorted_as(seen)) {
            (Some(n), _) => format!("row {}", crate::grid::thousands(n)),
            (None, sorted) if sorted.is_empty() => "one of the rows".to_owned(),
            (None, sorted) => format!("the row with {sorted}"),
        }
    }

    /// Its rows' changes as ClickHouse makes them: one INSERT for the new rows, and one
    /// statement for all that changes in the others.
    fn together(&self) -> (Vec<Statement>, Vec<Vec<Change>>) {
        let table = |rows| {
            write::together(Together {
                table: self.table.clone(),
                columns: self.columns.clone(),
                rows,
                deletes: !self.no_delete,
            })
        };
        let (mut statements, mut changes) = (Vec::new(), Vec::new());
        // Oldest first.
        let added: Vec<&NewRow> = self.added.iter().rev().collect();
        if !added.is_empty() {
            let row = |row: &&NewRow| {
                let given = |(col, cell): (usize, &NewCell)| match cell {
                    NewCell::Unset => None,
                    NewCell::Set(value) => Some((col, value.as_ref().map(|v| v.text.clone()))),
                };
                row.cells.iter().enumerate().filter_map(given).collect()
            };
            statements.push(table(Rows::New(added.iter().map(row).collect())));
            changes.push(added.iter().map(|row| Change::Added(row.id)).collect());
        }
        let changed = |key: &RowKey, to: Option<Vec<(usize, Option<String>)>>, was: Vec<_>| Changed {
            name: self.row_name(key),
            key: key.clone(),
            was,
            to,
        };
        let whole = |seen: &Seen| seen.values.iter().cloned().map(Some).collect::<Vec<_>>();
        let edited = self.rows.iter().map(|(key, cells)| {
            let to = cells.iter().map(|(col, edit)| (*col, edit.value.as_ref().map(|v| v.text.clone())));
            let was = match self.seen.get(key) {
                Some(seen) => whole(seen),
                // Only what was edited is known of it.
                None => {
                    let was = |col| cells.get(&col).map(|e| e.original.as_ref().map(|v| v.text.clone()));
                    // A long one was read whole to be edited, and is compared with a cell's part of it.
                    let whole = |was: &Option<String>| !was.as_deref().is_some_and(is_cut);
                    (0..self.columns.len()).map(|col| was(col).filter(whole)).collect()
                }
            };
            (changed(key, Some(to.collect()), was), Change::Edited(key.clone()))
        });
        let deleted = self.deleted.iter().map(|(key, values)| {
            let was = values.iter().cloned().map(Some).collect();
            (changed(key, None, was), Change::Deleted(key.clone()))
        });
        // All in one: it gives each piece of the table it changes another name, which one after it
        // wouldn't find.
        let (rows, made): (Vec<Changed>, Vec<Change>) = edited.chain(deleted).unzip();
        if !rows.is_empty() {
            statements.push(table(Rows::Old(rows)));
            changes.push(made);
        }
        (statements, changes)
    }

    /// A row's changes in words.
    fn lines(&self) -> Vec<Line> {
        let about = |key: &RowKey| {
            let Some(seen) = self.seen.get(key) else { return self.row_name(key) };
            let number = self.number(seen).map(|n| format!("row {}", crate::grid::thousands(n)));
            let all: Vec<String> =
                number.into_iter().chain([self.sorted_as(seen)]).filter(|part| !part.is_empty()).collect();
            if all.is_empty() { "one of the rows".to_owned() } else { all.join(", ") }
        };
        let edited = self.rows.iter().flat_map(|(key, cells)| {
            let about = about(key);
            cells.iter().map(move |(col, edit)| Line {
                change: Change::Edited(key.clone()),
                col: Some(*col),
                text: format!("{}: {}", self.columns[*col].name, brief(edit.original.as_deref())),
                to: Some(brief(edit.value.as_deref())),
                about: about.clone(),
            })
        });
        let deleted = self.deleted.iter().map(|(key, values)| {
            let rest = self.columns.iter().zip(values).filter(|(c, _)| c.fixed != Some(Fixed::Sorted));
            let rest: Vec<String> = rest.take(3).map(|(_, value)| brief(value.as_deref())).collect();
            Line {
                change: Change::Deleted(key.clone()),
                col: None,
                text: about(key),
                to: None,
                about: rest.join(", "),
            }
        });
        edited.chain(deleted).collect()
    }

    /// Takes a row's changes along to where it is now.
    fn rekey(&mut self, from: &RowKey, to: &RowKey) {
        if let Some(cells) = self.rows.remove(from) {
            self.rows.insert(to.clone(), cells);
        }
        if let Some(values) = self.deleted.remove(from) {
            self.deleted.insert(to.clone(), values);
        }
        if let Some(seen) = self.seen.remove(from) {
            self.seen.insert(to.clone(), seen);
        }
    }

    /// The table its changes make: a new one under the name it's been given.
    fn made(&self) -> TableRef {
        match &self.alter.create {
            Some(new) => TableRef { name: new.name.clone(), ..self.table.clone() },
            None => self.table.clone(),
        }
    }

    /// As the preview names it.
    fn label(&self) -> String {
        match &self.alter.create {
            Some(new) if new.name.is_empty() => "new table".to_owned(),
            Some(new) => new.name.clone(),
            None => self.label.clone(),
        }
    }
}

/// A table renamed, emptied or deleted, as Commit will run it.
#[derive(Clone, Debug)]
pub struct Staged {
    pub table: TableRef,
    pub label: String,
    pub action: TableAction,
}

/// One table's schema changes, as Commit will make them.
pub struct TableSchema {
    pub table: TableRef,
    pub label: String,
    /// Or why they can't be made.
    pub plan: Result<Plan, String>,
    pub troubles: Vec<Trouble>,
    pub probes: Vec<(Probe, alter::Change)>,
    /// Each change in words, for under SQLite's rebuild, which makes them all at once.
    pub described: Vec<(String, alter::Change)>,
}

/// The statements a commit will run for one table, for the preview: new rows
/// first, then edited ones, then deleted ones.
pub struct TableStatements {
    pub label: String,
    pub table: TableRef,
    pub statements: Vec<Statement>,
    /// What each statement does, in the same order: ClickHouse's to several rows, the others' to one.
    pub changes: Vec<Vec<Change>>,
}

#[derive(Clone, Default, PartialEq)]
pub struct ChangeSet {
    /// In the order tables were first changed.
    tables: Vec<TableChanges>,
    next_id: u64,
}

impl ChangeSet {
    fn table_mut(&mut self, info: &TableInfo, shape: &Shape) -> &mut TableChanges {
        let t = self.entry(info);
        // A table first changed in its structure has no columns noted yet.
        if t.columns.is_empty() {
            t.key = shape.key.clone();
            t.columns = shape.columns.clone();
            t.no_delete = shape.no_delete;
        }
        t
    }

    fn entry(&mut self, info: &TableInfo) -> &mut TableChanges {
        let index = match self.tables.iter().position(|t| t.table == info.table) {
            Some(index) => index,
            None => {
                self.tables.push(TableChanges::new(info.table.clone(), info.label.clone()));
                self.tables.len() - 1
            }
        };
        &mut self.tables[index]
    }

    /// The schema changes staged on a table.
    pub fn alter(&self, table: &TableRef) -> Option<&Alter> {
        self.table(table).map(|t| &t.alter).filter(|a| !a.is_empty())
    }

    /// Changes a table's staged schema changes, made against `structure`.
    pub fn edit_alter(
        &mut self,
        info: &TableInfo,
        structure: &Arc<Structure>,
        has_rows: bool,
        edit: impl FnOnce(&mut Alter),
    ) {
        let t = self.entry(info);
        if t.structure.is_none() || t.alter.is_empty() {
            t.structure = Some(structure.clone());
        }
        t.has_rows = has_rows;
        edit(&mut t.alter);
        self.tidy();
    }

    /// Each table's schema changes, planned for `dialect`, with what they run into.
    pub fn schema(&self, dialect: Dialect, can: Can) -> Vec<TableSchema> {
        self.tables
            .iter()
            .filter(|t| !t.alter.is_empty())
            .filter_map(|t| {
                let s = t.structure.as_deref()?;
                let mut troubles = alter::troubles(&t.alter, dialect, can, s, t.has_rows);
                match dialect {
                    // What it takes together, and doesn't, is its own.
                    Dialect::Duckdb => {
                        let beside = Beside {
                            rows: !t.rows.is_empty() || !t.added.is_empty() || !t.deleted.is_empty(),
                            renamed: matches!(t.action, Some((_, TableAction::Rename { .. }))),
                        };
                        troubles.extend(alter::duckdb::troubles(&t.alter, &t.table, s, beside));
                    }
                    Dialect::Clickhouse => {
                        troubles.extend(alter::clickhouse::troubles(&t.alter, &t.table, &t.label(), s));
                    }
                    Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => {}
                }
                Some(TableSchema {
                    table: t.table.clone(),
                    label: t.label(),
                    plan: alter::plan(&t.alter, dialect, can, &t.made(), s),
                    troubles,
                    probes: alter::probes(&t.alter, dialect, can, s),
                    described: alter::described(&t.alter, s, &t.table.name),
                })
            })
            .collect()
    }

    /// The probes each table's schema changes need, without planning them.
    pub fn probes(&self, dialect: Dialect, can: Can) -> Vec<(TableRef, String, Probe)> {
        self.tables
            .iter()
            .flat_map(|t| {
                let probes = match t.structure.as_deref() {
                    Some(s) => alter::probes(&t.alter, dialect, can, s),
                    None => Vec::new(),
                };
                probes.into_iter().map(|(p, _)| (t.table.clone(), t.label.clone(), p))
            })
            .collect()
    }

    /// Tables with schema changes staged.
    /// Whether any table has rows staged to be added or deleted.
    pub fn adds_or_deletes(&self) -> bool {
        self.tables.iter().any(|t| !t.added.is_empty() || !t.deleted.is_empty())
    }

    /// With the tables whose keys go with a unique key here (2026-12-11); not
    /// the new ones, which aren't there to change.
    pub fn altered_tables(&self) -> Vec<TableRef> {
        let mut out: Vec<TableRef> = Vec::new();
        for t in self.tables.iter().filter(|t| !t.alter.is_empty() && t.alter.create.is_none()) {
            for table in std::iter::once(&t.table).chain(t.alter.other_tables()) {
                if !out.contains(table) {
                    out.push(table.clone());
                }
            }
        }
        out
    }

    fn table(&self, table: &TableRef) -> Option<&TableChanges> {
        self.tables.iter().find(|t| &t.table == table)
    }

    /// Stages a new table (2026-12-12) under `key`, which stays its key while its
    /// name is typed; `start` puts in what it starts with.
    pub fn start_table(&mut self, key: &TableRef, structure: Arc<Structure>, start: impl FnOnce(&mut Alter)) {
        let info = TableInfo {
            table: key.clone(),
            label: String::new(),
            estimated_rows: Some(0),
            materialized: false,
            dictionary: false,
            partition_of: None,
        };
        let t = self.entry(&info);
        t.structure = Some(structure);
        t.has_rows = false;
        t.alter.create = Some(alter::NewTable::default());
        start(&mut t.alter);
    }

    /// The new tables staged: each one's key, and the table Commit makes.
    pub fn new_tables(&self) -> Vec<(TableRef, TableRef)> {
        self.tables.iter().filter(|t| t.alter.create.is_some()).map(|t| (t.table.clone(), t.made())).collect()
    }

    /// Whether `table` is a new table's key.
    pub fn is_new(&self, table: &TableRef) -> bool {
        self.table(table).is_some_and(|t| t.alter.create.is_some())
    }

    /// Throws away everything staged on a table: a new one, given up.
    pub fn forget(&mut self, table: &TableRef) {
        self.tables.retain(|t| &t.table != table);
    }

    /// Drops tables left with nothing staged.
    fn tidy(&mut self) {
        for t in self.tables.iter_mut().filter(|t| !t.seen.is_empty()) {
            let (rows, deleted) = (&t.rows, &t.deleted);
            t.seen.retain(|key, _| rows.contains_key(key) || deleted.contains_key(key));
        }
        self.tables.retain(|t| !t.is_empty());
    }

    /// Stages a table's rename, truncate or delete (WS-11). Truncate throws
    /// away the staged edits of the tables it empties, and Delete the table's
    /// edits and schema changes; Rename keeps them, to run first.
    pub fn stage_action(&mut self, info: &TableInfo, action: TableAction) {
        self.next_id += 1;
        let order = self.next_id;
        let emptied: Vec<TableRef> = match &action {
            TableAction::Truncate { also, .. } => also.clone(),
            _ => Vec::new(),
        };
        let t = self.entry(info);
        match &action {
            TableAction::Rename { .. } => {}
            TableAction::Truncate { .. } => t.clear_edits(),
            TableAction::Delete { .. } => {
                t.clear_edits();
                t.alter = Alter::default();
            }
        }
        t.action = Some((order, action));
        for t in self.tables.iter_mut().filter(|t| emptied.contains(&t.table)) {
            t.clear_edits();
        }
        self.tidy();
    }

    /// The rename, truncate or delete staged on a table.
    pub fn action(&self, table: &TableRef) -> Option<&TableAction> {
        self.table(table)?.action.as_ref().map(|(_, a)| a)
    }

    /// The table a staged truncate empties `table` along with.
    pub fn emptied_with(&self, table: &TableRef) -> Option<&TableRef> {
        self.tables.iter().find_map(|t| match &t.action {
            Some((_, TableAction::Truncate { also, .. })) if also.contains(table) => Some(&t.table),
            _ => None,
        })
    }

    /// Takes back a table's rename, truncate or delete, and with a delete the
    /// keys dropped on other tables to let it go.
    pub fn take_back_action(&mut self, table: &TableRef) {
        let Some(t) = self.tables.iter_mut().find(|t| &t.table == table) else { return };
        if let Some((_, TableAction::Delete { keys, .. })) = t.action.take() {
            for (other, key) in keys {
                self.take_back(&other, &alter::Change::DroppedKey(key));
            }
        }
        self.tidy();
    }

    /// What's still to do of a table's rename, truncate or delete, after a commit that did some.
    pub fn leave_action(&mut self, table: &TableRef, left: TableAction) {
        let staged = self.tables.iter_mut().find(|t| &t.table == table).and_then(|t| t.action.as_mut());
        if let Some((_, action)) = staged {
            *action = left;
        }
    }

    /// The renames, truncates and deletes, in the order they were staged.
    pub fn actions(&self) -> Vec<Staged> {
        let mut staged: Vec<(u64, Staged)> = self
            .tables
            .iter()
            .filter_map(|t| {
                let (order, action) = t.action.as_ref()?;
                Some((
                    *order,
                    Staged { table: t.table.clone(), label: t.label.clone(), action: action.clone() },
                ))
            })
            .collect();
        staged.sort_by_key(|(order, _)| *order);
        staged.into_iter().map(|(_, s)| s).collect()
    }

    /// Stages `value` for a saved row's cell, or unstages the cell when
    /// `value` is what it was when loaded.
    pub fn stage(
        &mut self,
        info: &TableInfo,
        shape: &Shape,
        key: RowKey,
        col: usize,
        original: Option<Value>,
        value: Option<Value>,
    ) {
        let t = self.table_mut(info, shape);
        if value == original {
            if let Some(row) = t.rows.get_mut(&key) {
                row.remove(&col);
                if row.is_empty() {
                    t.rows.remove(&key);
                }
            }
        } else {
            t.rows.entry(key).or_default().insert(col, CellEdit { original, value });
        }
        self.tidy();
    }

    /// Notes how a row that's just been staged was when it was read, and where among the rows
    /// shown: for ClickHouse, which has no key to find it by again.
    pub fn saw(&mut self, table: &TableRef, key: &RowKey, place: Option<u64>, values: &[Option<Box<str>>]) {
        if let Some(t) = self.tables.iter_mut().find(|t| &t.table == table)
            && (t.rows.contains_key(key) || t.deleted.contains_key(key))
            && !t.seen.contains_key(key)
        {
            let values = values.iter().take(t.columns.len());
            let values = values.map(|v| v.as_deref().map(str::to_owned)).collect();
            t.seen.insert(key.clone(), Arc::new(Seen { place, values }));
        }
    }

    /// The rows of a table as they're here now, in pages, and where each page starts: a changed
    /// row that has been moved is known by what's in it, and its changes go along.
    pub fn follow(&mut self, table: &TableRef, shape: &Shape, d: Dialect, pages: &[(u64, &[Row])]) {
        let Some(t) = self.tables.iter_mut().find(|t| &t.table == table).filter(|t| !t.seen.is_empty())
        else {
            return;
        };
        let rows = || pages.iter().flat_map(|(start, rows)| rows.iter().zip(*start..));
        let here: BTreeMap<RowKey, u64> =
            rows().filter_map(|(row, place)| Some((shape.row_key(d, row)?, place))).collect();
        // One that was on a page that isn't here is taken to be there still.
        let elsewhere = |seen: &Seen| {
            let on = |place: u64| {
                pages.iter().any(|(start, rows)| (*start..start + rows.len() as u64).contains(&place))
            };
            seen.place.is_some_and(|place| !on(place))
        };
        let put = |t: &mut TableChanges, key: &RowKey, place: u64| {
            if let Some(seen) = t.seen.get_mut(key)
                && seen.place != Some(place)
            {
                *seen = Arc::new(Seen { place: Some(place), values: seen.values.clone() });
            }
        };
        let mut gone = Vec::new();
        for key in t.seen.keys().cloned().collect::<Vec<_>>() {
            match here.get(&key) {
                Some(place) => put(t, &key, *place),
                None if elsewhere(&t.seen[&key]) => {}
                None => gone.push(key),
            }
        }
        for from in gone {
            let seen = t.seen[&from].clone();
            let same = |row: &Row| {
                row.len() >= seen.values.len()
                    && row.iter().zip(&seen.values).all(|(now, was)| now.as_deref() == was.as_deref())
            };
            let found = rows().filter(|(row, _)| same(row)).find_map(|(row, place)| {
                let key = shape.row_key(d, row)?;
                (!t.seen.contains_key(&key)).then_some((key, place))
            });
            if let Some((to, place)) = found {
                t.rekey(&from, &to);
                put(t, &to, place);
            }
        }
    }

    /// The table's rows are being read again, so none is known to be where it was shown.
    pub fn forget_places(&mut self, table: &TableRef) {
        if let Some(t) = self.tables.iter_mut().find(|t| &t.table == table) {
            for seen in t.seen.values_mut().filter(|seen| seen.place.is_some()) {
                *seen = Arc::new(Seen { place: None, values: seen.values.clone() });
            }
        }
    }

    /// Where a row is now, as the server has said.
    pub fn moved(&mut self, table: &TableRef, change: &Change, to: &RowKey) {
        if let Some(t) = self.tables.iter_mut().find(|t| &t.table == table)
            && let Change::Edited(from) | Change::Deleted(from) = change
        {
            t.rekey(from, to);
        }
    }

    /// The rows that are there and change, by their keys.
    pub fn changed_rows(&self) -> impl Iterator<Item = (&TableRef, Vec<&RowKey>)> {
        let all = self.tables.iter().map(|t| (&t.table, t.keys().collect::<Vec<_>>()));
        all.filter(|(_, keys)| !keys.is_empty())
    }

    /// The changes to a table's rows that are there, in words.
    pub fn lines(&self, table: &TableRef) -> Vec<Line> {
        self.table(table).map(TableChanges::lines).unwrap_or_default()
    }

    /// New rows, and other changes, to rows and to tables, as they're counted for the pending bar.
    pub fn new_and_other(&self) -> (usize, usize) {
        let new: usize = self.tables.iter().map(|t| t.added.len()).sum();
        (new, self.count() - new)
    }

    pub fn get(&self, table: &TableRef, key: &[KeyPart], col: usize) -> Option<&CellEdit> {
        self.table(table)?.rows.get(key)?.get(&col)
    }

    /// Adds a row at the top of the table's new ones; returns its id.
    pub fn add_row(
        &mut self,
        info: &TableInfo,
        shape: &Shape,
        cells: Vec<NewCell>,
        required: Vec<bool>,
    ) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.table_mut(info, shape).added.insert(0, NewRow { id, cells, required });
        id
    }

    /// New rows still missing a value Commit needs: their table, id and the
    /// columns' names.
    pub fn unfilled(&self) -> Vec<(TableRef, u64, Vec<String>)> {
        self.tables
            .iter()
            .flat_map(|t| {
                t.added.iter().filter_map(|row| {
                    let names: Vec<String> = row.unfilled().map(|i| t.columns[i].name.clone()).collect();
                    (!names.is_empty()).then(|| (t.table.clone(), row.id, names))
                })
            })
            .collect()
    }

    /// The table's new rows, newest first.
    pub fn added(&self, table: &TableRef) -> &[NewRow] {
        self.table(table).map_or(&[], |t| t.added.as_slice())
    }

    /// Sets a new row's cell. A number that was copied there and is left as it's written stays
    /// one, as a saved row's does, though what's typed is text.
    pub fn set_new(&mut self, table: &TableRef, id: u64, col: usize, cell: NewCell) {
        let same = |was: &NewCell| match (was, &cell) {
            (NewCell::Set(Some(was)), NewCell::Set(Some(now))) => {
                was.form == Form::Number && now.form == Form::Text && was.text == now.text
            }
            _ => false,
        };
        if let Some(t) = self.tables.iter_mut().find(|t| &t.table == table)
            && let Some(row) = t.added.iter_mut().find(|r| r.id == id)
            && let Some(slot) = row.cells.get_mut(col)
            && !same(slot)
        {
            *slot = cell;
        }
    }

    /// Stages a saved row's deletion, dropping its edits; `values` are as loaded.
    pub fn delete_row(&mut self, info: &TableInfo, shape: &Shape, key: RowKey, values: Vec<Option<String>>) {
        let t = self.table_mut(info, shape);
        t.rows.remove(&key);
        t.deleted.insert(key, values);
    }

    pub fn is_deleted(&self, table: &TableRef, key: &[KeyPart]) -> bool {
        self.table(table).is_some_and(|t| t.deleted.contains_key(key))
    }

    /// The table's deleted rows, with their values as loaded.
    pub fn deleted(&self, table: &TableRef) -> impl Iterator<Item = (&RowKey, &Vec<Option<String>>)> {
        self.table(table).into_iter().flat_map(|t| t.deleted.iter())
    }

    /// Takes back one change: a new row, a row's edits, or a deletion.
    pub fn drop_change(&mut self, table: &TableRef, change: &Change) {
        if let Some(t) = self.tables.iter_mut().find(|t| &t.table == table) {
            match change {
                Change::Added(id) => t.added.retain(|r| r.id != *id),
                Change::Edited(key) => {
                    t.rows.remove(key);
                }
                Change::Deleted(key) => {
                    t.deleted.remove(key);
                }
            }
        }
        self.tidy();
    }

    /// Takes back one saved row's edit to one cell.
    pub fn revert_cell(&mut self, table: &TableRef, key: &[KeyPart], col: usize) {
        if let Some(t) = self.tables.iter_mut().find(|t| &t.table == table)
            && let Some(row) = t.rows.get_mut(key)
        {
            row.remove(&col);
            if row.is_empty() {
                t.rows.remove(key);
            }
        }
        self.tidy();
    }

    /// Takes back the data edits, keeping schema changes: they landed (MySQL
    /// commits its schema changes on their own, after the edits).
    pub fn clear_edits(&mut self) {
        for t in &mut self.tables {
            t.clear_edits();
        }
        self.tidy();
    }

    /// Takes back one schema change.
    pub fn take_back(&mut self, table: &TableRef, change: &alter::Change) {
        if let Some(t) = self.tables.iter_mut().find(|t| &t.table == table)
            && let Some(s) = t.structure.clone()
        {
            t.alter.take_back(change, &s);
        }
        self.tidy();
    }

    /// Takes off what `steps` made of a table's schema changes, which stopped part-way after
    /// them (MySQL, ClickHouse): the rest is said of the table as it is `now`, when that could be
    /// read. `undone`: those of the last one's changes that were put back.
    pub fn landed(
        &mut self,
        table: &TableRef,
        steps: &[alter::Step],
        undone: &[alter::Change],
        now: Option<Arc<Structure>>,
    ) {
        if let Some(t) = self.tables.iter_mut().find(|t| &t.table == table)
            && let Some(s) = t.structure.clone()
        {
            t.alter.landed(steps, undone, &s);
            t.structure = Some(now.unwrap_or(s));
        }
        self.tidy();
    }

    /// Staged changes in one table: cells edited, rows added, rows deleted.
    pub fn count_in(&self, table: &TableRef) -> usize {
        self.table(table).map_or(0, TableChanges::count)
    }

    /// Staged cell edits, new rows and deleted rows in one table.
    pub fn edits_in(&self, table: &TableRef) -> usize {
        self.table(table).map_or(0, |t| {
            t.rows.values().map(BTreeMap::len).sum::<usize>() + t.added.len() + t.deleted.len()
        })
    }

    /// Staged changes in all tables.
    pub fn count(&self) -> usize {
        self.tables.iter().map(TableChanges::count).sum()
    }

    /// Tables with staged changes.
    pub fn tables(&self) -> usize {
        self.tables.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    pub fn clear(&mut self) {
        self.tables.clear();
    }

    /// The tables changed, in the order they were first changed.
    pub fn changed_tables(&self) -> impl Iterator<Item = &TableRef> {
        self.tables.iter().map(|t| &t.table)
    }

    /// An INSERT per new row (oldest first), an UPDATE per edited row and a
    /// DELETE per deleted one, grouped by table in the order they were changed. On ClickHouse
    /// one INSERT, and one statement for all the rest ([`write::together`]).
    pub fn statements(&self, dialect: Dialect) -> Vec<TableStatements> {
        self.tables
            .iter()
            .map(|t| {
                let (mut statements, mut changes) = match dialect {
                    Dialect::Clickhouse => {
                        let (statements, changes) = t.together();
                        let (label, table) = (t.label.clone(), t.table.clone());
                        return TableStatements { label, table, statements, changes };
                    }
                    Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => {
                        (Vec::new(), Vec::new())
                    }
                };
                for row in t.added.iter().rev() {
                    let values: Vec<Assignment<'_>> = row
                        .cells
                        .iter()
                        .enumerate()
                        .filter_map(|(col, cell)| match cell {
                            NewCell::Unset => None,
                            NewCell::Set(value) => {
                                let column = &t.columns[col];
                                Some(Assignment {
                                    column: &column.name,
                                    type_name: &column.type_name,
                                    numeric: column.numeric,
                                    value: value.as_deref(),
                                    form: value.as_ref().map_or(Form::Text, |v| v.form),
                                })
                            }
                        })
                        .collect();
                    statements.push(write::insert(dialect, &t.table, &values));
                    changes.push(vec![Change::Added(row.id)]);
                }
                for (key, cells) in &t.rows {
                    let set: Vec<Assignment<'_>> = cells
                        .iter()
                        .map(|(col, edit)| {
                            let column = &t.columns[*col];
                            Assignment {
                                column: &column.name,
                                type_name: &column.type_name,
                                numeric: column.numeric,
                                value: edit.value.as_deref(),
                                form: edit.value.as_ref().map_or(Form::Text, |v| v.form),
                            }
                        })
                        .collect();
                    statements.push(write::update(dialect, &t.table, &set, &key_values(&t.key, key)));
                    changes.push(vec![Change::Edited(key.clone())]);
                }
                for key in t.deleted.keys() {
                    statements.push(write::delete(dialect, &t.table, &key_values(&t.key, key)));
                    changes.push(vec![Change::Deleted(key.clone())]);
                }
                TableStatements { label: t.label.clone(), table: t.table.clone(), statements, changes }
            })
            // A table changed only in its structure has no edits to run.
            .filter(|t| !t.statements.is_empty())
            .collect()
    }
}

fn key_values<'a>(columns: &'a [KeyColumn], key: &[KeyPart]) -> Vec<KeyValue<'a>> {
    columns
        .iter()
        .zip(key)
        .map(|(k, value)| KeyValue {
            column: &k.name,
            type_name: &k.type_name,
            numeric: k.numeric,
            value: value.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(name: &str) -> (TableInfo, Shape) {
        let info = TableInfo {
            table: TableRef { schema: None, name: name.into(), is_view: false },
            label: name.into(),
            estimated_rows: None,
            materialized: false,
            dictionary: false,
            partition_of: None,
        };
        let shape = Shape {
            columns: vec![Column::for_tests("id", "INTEGER", true), Column::for_tests("name", "TEXT", false)],
            key: vec![KeyColumn { name: "id".into(), type_name: "INTEGER".into(), numeric: true }],
            order: Vec::new(),
            apart: Vec::new(),
            indexes: Vec::new(),
            rows: 3,
            rows_exact: true,
            size: None,
            read_only: None,
            no_delete: false,
        };
        (info, shape)
    }

    fn key(id: &str) -> RowKey {
        vec![KeyPart::Text(id.to_owned())]
    }

    #[test]
    fn edits_span_tables_and_are_found_by_key() {
        let (plans, plans_shape) = table("plans");
        let (customers, customers_shape) = table("customers");
        let mut changes = ChangeSet::default();
        changes.stage(&plans, &plans_shape, key("1"), 1, Some("starter".into()), Some("trial".into()));
        changes.stage(&customers, &customers_shape, key("7"), 1, Some("Ada".into()), None);
        changes.stage(
            &customers,
            &customers_shape,
            key("9"),
            1,
            Some("Alan".into()),
            Some("A. Turing".into()),
        );

        assert_eq!((changes.count(), changes.tables()), (3, 2));
        assert_eq!(changes.count_in(&customers.table), 2);
        assert_eq!(changes.get(&plans.table, &key("1"), 1).unwrap().value.as_deref(), Some("trial"));
        assert_eq!(changes.get(&customers.table, &key("7"), 1).unwrap().value, None);

        let previews: Vec<(String, Vec<String>)> = changes
            .statements(Dialect::Sqlite)
            .into_iter()
            .map(|t| (t.label, t.statements.into_iter().map(|s| s.preview).collect()))
            .collect();
        assert_eq!(
            previews,
            [
                (
                    "plans".to_owned(),
                    vec!["UPDATE \"plans\" SET \"name\" = 'trial' WHERE \"id\" = 1;".to_owned()]
                ),
                (
                    "customers".to_owned(),
                    vec![
                        "UPDATE \"customers\" SET \"name\" = NULL WHERE \"id\" = 7;".to_owned(),
                        "UPDATE \"customers\" SET \"name\" = 'A. Turing' WHERE \"id\" = 9;".to_owned(),
                    ]
                ),
            ]
        );
    }

    #[test]
    fn editing_back_to_the_original_unstages() {
        let (plans, shape) = table("plans");
        let mut changes = ChangeSet::default();
        changes.stage(&plans, &shape, key("1"), 1, Some("starter".into()), Some("trial".into()));
        changes.stage(&plans, &shape, key("1"), 1, Some("starter".into()), Some("starter".into()));
        assert!(changes.is_empty());
        assert_eq!(changes.count_in(&plans.table), 0);
    }

    /// What's typed is text, which a column made for anything would keep as that.
    #[test]
    fn a_copied_number_stays_one_until_it_s_changed() {
        let (plans, shape) = table("plans");
        let number = |text: &str| NewCell::Set(Some(Value { text: text.into(), form: Form::Number }));
        let mut changes = ChangeSet::default();
        let id = changes.add_row(&plans, &shape, vec![NewCell::Unset, number("5")], vec![false; 2]);
        for (typed, now, sql) in [
            (Some("5"), number("5"), "5"),
            (Some("6"), NewCell::Set(Some("6".into())), "'6'"),
            (Some("5"), NewCell::Set(Some("5".into())), "'5'"),
            (None, NewCell::Set(None), "NULL"),
        ] {
            changes.set_new(&plans.table, id, 1, NewCell::Set(typed.map(Into::into)));
            assert_eq!(changes.added(&plans.table)[0].cells[1], now, "{typed:?}");
            let statement = &changes.statements(Dialect::Sqlite)[0].statements[0];
            assert_eq!(statement.preview, format!("INSERT INTO \"plans\" (\"name\") VALUES ({sql});"));
        }
    }

    #[test]
    fn new_rows_insert_what_was_given_and_deletes_drop_their_edits() {
        let (plans, mut shape) = table("plans");
        shape.columns.push(Column::for_tests("seats", "INTEGER", true));
        let mut changes = ChangeSet::default();
        let required = vec![false, true, false];
        let first = changes.add_row(&plans, &shape, vec![NewCell::Unset; 3], required.clone());
        assert_eq!(changes.unfilled()[0].2, ["name"]);
        changes.set_new(&plans.table, first, 1, NewCell::Set(Some("team".into())));
        changes.set_new(&plans.table, first, 2, NewCell::Set(None));
        let second = changes.add_row(&plans, &shape, vec![NewCell::Unset; 3], vec![false; 3]);
        assert!(changes.unfilled().is_empty(), "the first row's name is set now");
        assert_eq!(changes.added(&plans.table).iter().map(|r| r.id).collect::<Vec<_>>(), [second, first]);

        changes.stage(&plans, &shape, key("1"), 1, Some("starter".into()), Some("trial".into()));
        changes.delete_row(&plans, &shape, key("1"), vec![Some("1".into()), Some("starter".into()), None]);
        changes.delete_row(&plans, &shape, key("3"), vec![Some("3".into()), Some("scale".into()), None]);
        assert!(changes.get(&plans.table, &key("1"), 1).is_none(), "a deleted row's edits go with it");
        assert_eq!(changes.count_in(&plans.table), 4);

        let t = &changes.statements(Dialect::Sqlite)[0];
        let previews: Vec<&str> = t.statements.iter().map(|s| s.preview.as_str()).collect();
        assert_eq!(
            previews,
            [
                "INSERT INTO \"plans\" (\"name\", \"seats\") VALUES ('team', NULL);",
                "INSERT INTO \"plans\" DEFAULT VALUES;",
                "DELETE FROM \"plans\" WHERE \"id\" = 1;",
                "DELETE FROM \"plans\" WHERE \"id\" = 3;",
            ]
        );
        assert_eq!(t.changes[0], [Change::Added(first)]);

        // Dropping changes one at a time, until nothing is staged.
        changes.drop_change(&plans.table, &Change::Deleted(key("1")));
        changes.drop_change(&plans.table, &Change::Added(second));
        assert_eq!(changes.count(), 2);
        changes.drop_change(&plans.table, &Change::Added(first));
        changes.drop_change(&plans.table, &Change::Deleted(key("3")));
        assert!(changes.is_empty());
    }

    #[test]
    fn a_table_action_throws_away_what_it_would_undo_and_runs_in_the_order_staged() {
        let (plans, plans_shape) = table("plans");
        let (customers, customers_shape) = table("customers");
        let (documents, _) = table("documents");
        let mut changes = ChangeSet::default();
        changes.stage(&plans, &plans_shape, key("1"), 1, Some("starter".into()), Some("trial".into()));
        changes.stage(&customers, &customers_shape, key("7"), 1, Some("Ada".into()), None);

        // A rename keeps the table's edits, to write first under the old name.
        changes.stage_action(&documents, TableAction::Rename { to: "papers".into(), views: Vec::new() });
        // A truncate drops the edits of every table it empties.
        let truncate = TableAction::Truncate { also: vec![customers.table.clone()], restart: false };
        changes.stage_action(&plans, truncate);
        assert_eq!(changes.edits_in(&plans.table), 0);
        assert_eq!(changes.edits_in(&customers.table), 0, "emptied with plans");
        assert_eq!(changes.emptied_with(&customers.table), Some(&plans.table));
        assert_eq!((changes.count(), changes.tables()), (2, 2));

        let order: Vec<&str> = changes.actions().iter().map(|a| a.action.verb()).collect();
        assert_eq!(order, ["rename", "truncate"]);
        changes.take_back_action(&documents.table);
        assert_eq!(changes.actions().len(), 1);
        changes.take_back_action(&plans.table);
        assert!(changes.is_empty());
    }

    #[test]
    fn two_cells_in_one_row_make_one_update() {
        let (plans, mut shape) = table("plans");
        shape.columns.push(Column::for_tests("seats", "INTEGER", true));
        let mut changes = ChangeSet::default();
        changes.stage(&plans, &shape, key("1"), 1, Some("starter".into()), Some("trial".into()));
        changes.stage(&plans, &shape, key("1"), 2, Some("3".into()), Some("5".into()));
        let statements = &changes.statements(Dialect::Sqlite)[0].statements;
        assert_eq!(statements.len(), 1);
        assert_eq!(
            statements[0].preview,
            "UPDATE \"plans\" SET \"name\" = 'trial', \"seats\" = 5 WHERE \"id\" = 1;"
        );
    }

    // ---- ClickHouse, whose rows move ----

    fn moving() -> (TableInfo, Shape) {
        let (info, mut shape) = table("t");
        let part = |name: &str| KeyColumn { name: name.into(), type_name: "String".into(), numeric: false };
        shape.key = vec![part("_part"), part("_part_offset")];
        shape.columns[0].fixed = Some(Fixed::Sorted);
        (info, shape)
    }

    fn at(part: &str, offset: u32) -> RowKey {
        vec![KeyPart::Text(part.into()), KeyPart::Text(offset.to_string())]
    }

    /// `id`, `name`, and where the row is.
    fn row(id: &str, name: &str, part: &str, offset: u32) -> Row {
        [id, name, part, &offset.to_string()].map(|v| Some(Box::from(v))).into()
    }

    /// Stages another name for the row in `place`.
    fn rename(changes: &mut ChangeSet, rows: &[Row], place: usize, to: &str) {
        let (info, shape) = moving();
        let key = shape.row_key(Dialect::Clickhouse, &rows[place]).unwrap();
        let was = rows[place][1].as_deref().map(Value::from);
        changes.stage(&info, &shape, key.clone(), 1, was, Some(to.into()));
        changes.saw(&info.table, &key, Some(place as u64), &rows[place]);
    }

    fn delete(changes: &mut ChangeSet, rows: &[Row], place: usize) {
        let (info, shape) = moving();
        let key = shape.row_key(Dialect::Clickhouse, &rows[place]).unwrap();
        let shown = rows[place][..2].iter().map(|v| v.as_deref().map(str::to_owned));
        changes.delete_row(&info, &shape, key.clone(), shown.collect());
        changes.saw(&info.table, &key, Some(place as u64), &rows[place]);
    }

    fn follow(changes: &mut ChangeSet, start: u64, rows: &[Row]) {
        let (info, shape) = moving();
        changes.follow(&info.table, &shape, Dialect::Clickhouse, &[(start, rows)]);
    }

    fn words(changes: &ChangeSet) -> Vec<String> {
        let lines = changes.lines(&moving().0.table);
        lines.iter().map(|l| format!("{} {:?} {}", l.text, l.to.as_deref().unwrap_or("-"), l.about)).collect()
    }

    fn sql(changes: &ChangeSet) -> String {
        changes.statements(Dialect::Clickhouse)[0].statements.last().unwrap().sql.clone()
    }

    /// The server has put the rows together in another piece. Read again, each change is found on
    /// the row that's the same in everything, wherever that is now.
    #[test]
    fn changes_go_along_with_their_rows() {
        let rows = [row("1", "a", "p1", 0), row("2", "b", "p1", 1), row("3", "c", "p2", 0)];
        let mut changes = ChangeSet::default();
        rename(&mut changes, &rows, 1, "B");
        delete(&mut changes, &rows, 2);
        assert_eq!(words(&changes), ["name: b \"B\" row 2, id 2", "row 3, id 3 \"-\" c"]);
        let now = [
            row("0", "new", "p9", 0),
            row("1", "a", "p9", 1),
            row("2", "b", "p9", 2),
            row("3", "c", "p9", 3),
        ];
        follow(&mut changes, 0, &now);
        let t = moving().0.table;
        assert!(changes.get(&t, &at("p9", 2), 1).is_some() && changes.is_deleted(&t, &at("p9", 3)));
        assert!(changes.get(&t, &at("p1", 1), 1).is_none() && !changes.is_deleted(&t, &at("p2", 0)));
        assert_eq!(words(&changes), ["name: b \"B\" row 3, id 2", "row 4, id 3 \"-\" c"]);
        assert!(sql(&changes).contains("('p9', 2)") && !sql(&changes).contains("p1"));
        assert_eq!(changes.count(), 2);
    }

    /// Of two rows that are the same in everything, each has a change of its own.
    #[test]
    fn two_that_are_the_same_don_t_share_a_row() {
        let rows = [row("1", "a", "p1", 0), row("1", "a", "p1", 1), row("1", "a", "p1", 2)];
        let mut changes = ChangeSet::default();
        rename(&mut changes, &rows, 0, "first");
        rename(&mut changes, &rows, 2, "last");
        let now = [row("1", "a", "p2", 0), row("1", "a", "p2", 1), row("1", "a", "p2", 2)];
        follow(&mut changes, 0, &now);
        let t = moving().0.table;
        let named: Vec<_> =
            (0..3).filter_map(|n| changes.get(&t, &at("p2", n), 1)?.value.as_deref()).collect();
        assert_eq!(named.len(), 2);
        assert!(named.contains(&"first") && named.contains(&"last"));
    }

    /// One that isn't among the rows here keeps its place: it's on another page, or someone has
    /// changed it, which only the server can say.
    #[test]
    fn what_isn_t_seen_stays_as_it_was() {
        let rows = [row("1", "a", "p1", 0), row("2", "b", "p1", 1)];
        let mut changes = ChangeSet::default();
        rename(&mut changes, &rows, 1, "B");
        let t = moving().0.table;
        for (start, now) in [(1000, row("2", "b", "p2", 1)), (1, row("2", "other", "p2", 1))] {
            follow(&mut changes, start, &[now]);
            assert!(changes.get(&t, &at("p1", 1), 1).is_some(), "{start}");
        }
        // Read again from the start, where it was says nothing any more.
        changes.forget_places(&t);
        assert_eq!(words(&changes), ["name: b \"B\" id 2"]);
        follow(&mut changes, 0, &[row("2", "b", "p2", 0)]);
        assert_eq!(words(&changes), ["name: b \"B\" row 1, id 2"]);
    }

    /// Where the server says a row is, its changes are.
    #[test]
    fn a_row_the_server_found_is_changed_where_it_is() {
        let rows = [row("1", "a", "p1", 0), row("2", "b", "p1", 1)];
        let mut changes = ChangeSet::default();
        rename(&mut changes, &rows, 1, "B");
        delete(&mut changes, &rows, 0);
        let t = moving().0.table;
        changes.moved(&t, &Change::Edited(at("p1", 1)), &at("p7", 4));
        changes.moved(&t, &Change::Deleted(at("p1", 0)), &at("p7", 3));
        assert!(sql(&changes).contains("('p7', 4)") && sql(&changes).contains("('p7', 3)"));
        assert!(!sql(&changes).contains("p1"));
        // Taken back, a row's nothing to follow.
        changes.drop_change(&t, &Change::Edited(at("p7", 4)));
        changes.drop_change(&t, &Change::Deleted(at("p7", 3)));
        assert!(changes.is_empty());
    }
}
