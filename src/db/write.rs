//! Writing staged changes back: an INSERT per new row, an UPDATE per edited
//! row, a DELETE per deleted one, all run in one transaction, so a commit
//! lands completely or not at all. Schema changes (WS-9) run after them: in
//! the same transaction on PostgreSQL and SQLite, while MySQL commits each one
//! as it runs, so there the edits commit first and a failure says how far it got.
//!
//! Values travel as text, like everything the grid reads. PostgreSQL and DuckDB get
//! an explicit cast to each column's type (`CAST($1 AS jsonb)`); MySQL and SQLite
//! convert text to the column's type themselves.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use super::alter::Change;
use super::alter::clickhouse::Work;
use super::browse::{Column, Dialect, KeyPart, RowKey, TableRef};
use super::bytes::Form;
use super::can::Want;
use super::{Failure, Session, clickhouse_driver};

/// One statement to run, and how it reads in the preview.
#[derive(Clone, Debug, PartialEq)]
pub struct Statement {
    pub sql: String,
    pub params: Vec<String>,
    /// The same statement with literal values, for people to read.
    pub preview: String,
    /// What it does to each row, when it's one that changes several ([`together`]).
    pub together: Option<Arc<Together>>,
}

impl Statement {
    /// One that stands for itself.
    pub fn alone(sql: String, params: Vec<String>, preview: String) -> Self {
        Statement { sql, params, preview, together: None }
    }
}

/// A table's new rows, or what changes in those it has, made with one statement. ClickHouse goes
/// through whole pieces of a table for each statement that changes it, however few the rows, and
/// has no transaction to put several in (reports/ClickHouse.md, "Editing rows").
#[derive(Clone, Debug, PartialEq)]
pub struct Together {
    pub table: TableRef,
    pub columns: Vec<Column>,
    pub rows: Rows,
    /// Whether its rows can be deleted with a DELETE.
    pub deletes: bool,
}

impl Together {
    /// How many changes it makes, as the pending bar counts them.
    pub fn count(&self) -> usize {
        match &self.rows {
            Rows::New(rows) => rows.len(),
            Rows::Old(rows) => rows.iter().map(Changed::count).sum(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Rows {
    /// Each with the columns it's given values for. The rest have their defaults.
    New(Vec<Vec<(usize, Option<String>)>>),
    Old(Vec<Changed>),
}

/// A row that's there, and what becomes of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Changed {
    /// As messages call it: "row 3".
    pub name: String,
    pub key: RowKey,
    /// What its cells showed when it was read; `None` for one that isn't known.
    pub was: Vec<Option<Option<String>>>,
    /// The columns to set; `None` to delete it.
    pub to: Option<Vec<(usize, Option<String>)>>,
}

impl Changed {
    /// As the pending bar counts them: a cell each, or the row that's deleted.
    pub fn count(&self) -> usize {
        self.to.as_ref().map_or(1, Vec::len)
    }
}

/// The statement that makes them. ClickHouse's alone, for now.
pub fn together(what: Together) -> Statement {
    clickhouse_driver::edits::statement(what)
}

/// The statement for new rows as Preview SQL has it, a line for each of them.
pub fn insert_lines(what: &Together) -> Vec<String> {
    clickhouse_driver::edits::insert_lines(what)
}

/// A commit while it runs, to whoever's looking on. Only ClickHouse's says anything: the others'
/// are over in a moment.
#[derive(Debug)]
pub struct Watch {
    /// When Stop was pressed.
    stop: OnceLock<Instant>,
    can_stop: AtomicBool,
    /// Past 100 while it isn't known.
    percent: AtomicU8,
    pause: Mutex<Option<Pause>>,
}

/// What a commit waits for, where there's no telling how far it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pause {
    /// Nothing has been asked for yet: the server is putting together the pieces of the table that
    /// have the rows.
    Merge,
    /// Nor here: it's still at someone's change to the table from before.
    Earlier,
    /// It has been called off, and the server is still at the piece of the table it was on.
    Piece,
    /// It has been called off, and what was done to the table's rows is undone.
    Back,
}

impl Default for Watch {
    fn default() -> Self {
        Watch {
            stop: OnceLock::new(),
            can_stop: AtomicBool::new(false),
            percent: AtomicU8::new(255),
            pause: Mutex::new(None),
        }
    }
}

impl Watch {
    pub fn stop(&self) {
        self.stop.get_or_init(Instant::now);
    }

    pub fn was_stopped(&self) -> bool {
        self.stop.get().is_some()
    }

    pub(super) fn stopped_at(&self) -> Option<Instant> {
        self.stop.get().copied()
    }

    /// Comes back once Stop is pressed.
    pub(super) async fn stopped(&self) {
        while !self.was_stopped() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }

    /// Whether a Stop would be heard. Not while it's a statement that lands whole at once.
    pub fn can_stop(&self) -> bool {
        self.can_stop.load(Ordering::SeqCst)
    }

    pub(super) fn hears_stop(&self, hears: bool) {
        self.can_stop.store(hears, Ordering::SeqCst);
    }

    /// How far it is, in hundredths.
    pub fn percent(&self) -> Option<u8> {
        Some(self.percent.load(Ordering::SeqCst)).filter(|percent| *percent <= 100)
    }

    pub fn pause(&self) -> Option<Pause> {
        *self.pause.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn waits_for(&self, pause: Option<Pause>) {
        *self.pause.lock().unwrap_or_else(PoisonError::into_inner) = pause;
    }

    /// Another kind of work comes next, and it isn't known how far that is.
    pub(super) fn starts_over(&self) {
        self.percent.store(255, Ordering::SeqCst);
    }

    pub(super) fn reached(&self, percent: u8) {
        self.percent.store(percent, Ordering::SeqCst);
    }
}

/// What a commit of these rows takes, past the rows themselves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Toll {
    /// How many rows the server goes through to change them. `None` where each is found by its
    /// key, and where the server doesn't say.
    pub rows: Option<u64>,
    /// The materialized views that take in the table's new rows and never hear of these changes.
    pub copied_to: Vec<String>,
}

/// What changing the rows of `table` with these keys takes ([`Toll`]).
pub async fn toll(session: &Session, table: &TableRef, rows: &[RowKey]) -> Result<Toll, Failure> {
    session.catalog().toll(table, rows).await
}

/// A column to set. `value: None` sets it to NULL.
pub struct Assignment<'a> {
    pub column: &'a str,
    pub type_name: &'a str,
    pub numeric: bool,
    pub value: Option<&'a str>,
    /// Whether `value` is bytes, as a cell shows them, not the letters it's written in.
    pub form: Form,
}

impl Assignment<'_> {
    /// Its bytes as a literal, where the database doesn't take them as text.
    fn literal_bytes(&self, d: Dialect) -> Option<String> {
        self.value.and_then(|v| d.cell_literal(self.form, v))
    }

    /// The value for people to read, which for bytes is what runs.
    fn preview(&self, d: Dialect) -> String {
        self.literal_bytes(d).unwrap_or_else(|| literal(d, self.value, self.numeric))
    }
}

/// One part of the key that finds the row.
pub struct KeyValue<'a> {
    pub column: &'a str,
    pub type_name: &'a str,
    pub numeric: bool,
    pub value: KeyPart,
}

impl KeyValue<'_> {
    /// `column = value`, with what goes as text bound.
    fn matches(&self, d: Dialect, params: &mut Vec<String>) -> String {
        let value = self.value.sql(|text| {
            params.push(text.to_owned());
            d.parameter(params.len(), Some(&pg_cast(self.type_name)))
        });
        format!("{} = {value}", d.quote(self.column))
    }

    /// The same for people to read.
    fn preview(&self, d: Dialect) -> String {
        format!("{} = {}", d.quote(self.column), self.value.sql(|text| literal(d, Some(text), self.numeric)))
    }
}

/// `UPDATE <table> SET ... WHERE <key> = ...` for one row.
pub fn update(d: Dialect, table: &TableRef, set: &[Assignment<'_>], key: &[KeyValue<'_>]) -> Statement {
    let mut params = Vec::new();
    let mut bind = |value: &str, type_name: &str| -> String {
        params.push(value.to_owned());
        d.parameter(params.len(), Some(&pg_cast(type_name)))
    };
    let sets: Vec<String> = set
        .iter()
        .map(|a| {
            let value = match (a.literal_bytes(d), a.value) {
                (Some(bytes), _) => bytes,
                (None, Some(v)) => bind(v, a.type_name),
                (None, None) => "NULL".into(),
            };
            format!("{} = {value}", d.quote(a.column))
        })
        .collect();
    let wheres: Vec<String> = key.iter().map(|k| k.matches(d, &mut params)).collect();
    let target = d.qualified(table);
    let sql = format!("UPDATE {target} SET {} WHERE {}", sets.join(", "), wheres.join(" AND "));

    let preview_sets: Vec<String> =
        set.iter().map(|a| format!("{} = {}", d.quote(a.column), a.preview(d))).collect();
    let preview_wheres: Vec<String> = key.iter().map(|k| k.preview(d)).collect();
    let preview =
        format!("UPDATE {target} SET {} WHERE {};", preview_sets.join(", "), preview_wheres.join(" AND "));
    Statement::alone(sql, params, preview)
}

/// `INSERT INTO <table> (...) VALUES (...)` for one new row. Columns left out
/// are the database's to fill: its default, or the next key.
pub fn insert(d: Dialect, table: &TableRef, values: &[Assignment<'_>]) -> Statement {
    let target = d.qualified(table);
    if values.is_empty() {
        let sql = match d {
            Dialect::Mysql => format!("INSERT INTO {target} () VALUES ()"),
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => {
                format!("INSERT INTO {target} DEFAULT VALUES")
            }
        };
        let preview = format!("{sql};");
        return Statement::alone(sql, Vec::new(), preview);
    }
    let mut params = Vec::new();
    let names: Vec<String> = values.iter().map(|a| d.quote(a.column)).collect();
    let binds: Vec<String> = values
        .iter()
        .map(|a| match (a.literal_bytes(d), a.value) {
            (Some(bytes), _) => bytes,
            (None, None) => "NULL".into(),
            (None, Some(v)) => {
                params.push(v.to_owned());
                d.parameter(params.len(), Some(&pg_cast(a.type_name)))
            }
        })
        .collect();
    let shown: Vec<String> = values.iter().map(|a| a.preview(d)).collect();
    let columns = names.join(", ");
    Statement::alone(
        format!("INSERT INTO {target} ({columns}) VALUES ({})", binds.join(", ")),
        params,
        format!("INSERT INTO {target} ({columns}) VALUES ({});", shown.join(", ")),
    )
}

/// `DELETE FROM <table> WHERE <key> = ...` for one row.
pub fn delete(d: Dialect, table: &TableRef, key: &[KeyValue<'_>]) -> Statement {
    let mut params = Vec::new();
    let wheres: Vec<String> = key.iter().map(|k| k.matches(d, &mut params)).collect();
    let shown: Vec<String> = key.iter().map(|k| k.preview(d)).collect();
    let target = d.qualified(table);
    Statement::alone(
        format!("DELETE FROM {target} WHERE {}", wheres.join(" AND ")),
        params,
        format!("DELETE FROM {target} WHERE {};", shown.join(" AND ")),
    )
}

/// The type PostgreSQL casts a value to on its way into a column. An explicit
/// cast to varchar(10) or char(2) cuts a longer value short without a word,
/// where storing it in the column refuses it: so text goes in as text of any
/// length, and the column's own length is what checks it.
fn pg_cast(type_name: &str) -> String {
    let (base, array) = match type_name.strip_suffix("[]") {
        Some(base) => (base, "[]"),
        None => (type_name, ""),
    };
    let lower = base.trim().to_ascii_lowercase();
    let sized = |prefix: &str| lower.starts_with(prefix) && lower.ends_with(')');
    let cast = if sized("character varying(") || sized("varchar(") {
        "character varying"
    } else if sized("bit varying(") || sized("varbit(") {
        "bit varying"
    } else if lower == "character"
        || lower == "char"
        || lower == "bpchar"
        || sized("character(")
        || sized("char(")
        || sized("bpchar(")
    {
        "text"
    } else {
        return type_name.to_owned();
    };
    format!("{cast}{array}")
}

/// A value as a SQL literal, for reading: numbers bare, text quoted.
pub(crate) fn literal(d: Dialect, value: Option<&str>, numeric: bool) -> String {
    match value {
        None => "NULL".into(),
        Some(v) if numeric && d.bare_number(v) => v.to_owned(),
        Some(v) => d.text_literal(v),
    }
}

/// One table's schema statements, in order.
#[derive(Clone, Debug, PartialEq)]
pub struct SchemaRun {
    pub statements: Vec<String>,
    /// A SQLite rebuild: foreign keys off around it, checked before COMMIT.
    pub rebuild: bool,
    /// What goes on after a statement was answered, on ClickHouse, where there's any.
    pub follow: Option<Follow>,
}

impl SchemaRun {
    /// Statements that are done once they're answered.
    pub fn of(statements: Vec<String>) -> SchemaRun {
        SchemaRun { statements, rebuild: false, follow: None }
    }
}

/// What the server goes on with once it has answered a table's statements.
#[derive(Clone, Debug, PartialEq)]
pub struct Follow {
    pub table: TableRef,
    /// What each statement leaves it to do.
    pub works: Vec<Vec<Work>>,
    /// How many changes each of them makes.
    pub makes: Vec<usize>,
}

/// Why a commit stopped, and what had landed before it did. Only MySQL and ClickHouse land
/// anything then: one commits each schema change as it runs, the other every statement.
#[derive(Debug)]
pub struct CommitFailure {
    pub failure: Box<Failure>,
    pub edits_landed: bool,
    /// Where only some of the edits landed, which: a statement, by its place among those run,
    /// and one of its rows.
    pub rows_landed: Vec<(usize, usize)>,
    /// Rows that aren't where their statement says, and where each is now, named as in
    /// `rows_landed`. What's run is only ever what the window shows, so it's for the window to
    /// write the statement again (2026-12-29).
    pub moved: Vec<((usize, usize), RowKey)>,
    /// Its message says by itself what became of the commit.
    pub told: bool,
    /// How many of the statements that change rows were sent, where they aren't all sent or none
    /// kept: the server has seen no others.
    pub sent: Option<usize>,
    /// Per table, how many of its schema statements ran.
    pub schema_landed: Vec<usize>,
    /// What ran of them and what became of it, where that's more than how many did (ClickHouse,
    /// which goes on with a statement after it has answered).
    pub schema: Option<Box<SchemaRan>>,
    /// The connection went before the server said how the last thing asked of it ended:
    /// it may be done or not, and [`Self::failure`] says so ([`IN_DOUBT`]).
    pub in_doubt: bool,
}

/// The changes to tables that a commit got to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SchemaRan {
    /// Every statement that was sent, with those that put something back.
    pub sent: Vec<String>,
    /// The changes that were put back, or never made, by the last one that ran, each with its
    /// table by its place among those changed.
    pub undone: Vec<(usize, Change)>,
}

/// What's said of a commit the server never answered.
pub const IN_DOUBT: &str = "May already be saved: the connection dropped before the server answered";

impl From<Failure> for CommitFailure {
    fn from(failure: Failure) -> Self {
        CommitFailure {
            failure: Box::new(failure),
            edits_landed: false,
            rows_landed: Vec::new(),
            moved: Vec::new(),
            told: false,
            sent: None,
            schema_landed: Vec::new(),
            schema: None,
            in_doubt: false,
        }
    }
}

impl CommitFailure {
    /// What was put back of the table that's at this place among those changed.
    pub fn undone_in(&self, table: usize) -> Vec<Change> {
        let undone = self.schema.iter().flat_map(|ran| &ran.undone);
        undone.filter(|(at, _)| *at == table).map(|(_, change)| change.clone()).collect()
    }
}

/// An edit that matched no row, or more than one: said the same on every database.
pub(super) fn not_one(statement: &Statement, rows: u64) -> Failure {
    Failure::new(
        format!("{} matched {rows} rows, not 1", statement.preview),
        "Nothing was committed. The row may have been changed or deleted since it was loaded; \
         reload the table and try again. Your edits are still staged.",
    )
}

/// A COMMIT the connection went in the middle of, as `failure` tells it. The server may have
/// carried it out, the answer lost on its way, or never had it: that looks the same from here.
pub(super) fn unanswered(failure: Failure) -> CommitFailure {
    let means = "OttoSQL can't tell whether it went through, so your changes are still staged. Refresh \
                 shows what's in the table now: a new row that's already there would be added twice.";
    CommitFailure { in_doubt: true, ..in_doubt(failure, means).into() }
}

/// `failure`, of a connection, said as the doubt it leaves: what that means, then the error's
/// own words.
pub(super) fn in_doubt(failure: Failure, means: &str) -> Failure {
    let how = failure.hint.unwrap_or(failure.message);
    Failure { message: IN_DOUBT.to_owned(), hint: Some(format!("{means} The error: {how}")), ..failure }
}

/// What a failure means for the commit, after the database's own words.
pub(super) fn while_running(statement: Option<&Statement>) -> String {
    match statement {
        Some(s) => format!("While running {} Nothing was committed; your edits are still staged.", s.preview),
        None => "Nothing was committed; your edits are still staged.".to_owned(),
    }
}

/// The same of a schema change, which has no preview but itself.
pub(super) fn while_changing(sql: &str) -> String {
    format!("While running {}. Nothing was committed; your changes are still staged.", one_line(sql))
}

pub(super) fn one_line(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Runs the edits in one transaction; each must match exactly one row, and if
/// any fails or doesn't, nothing is written.
///
/// MySQL normally counts rows *changed*, so an UPDATE that sets a value a row
/// already has would read as 0. sqlx connects with the found-rows flag, which
/// makes it count rows matched, so the same check holds there too.
pub async fn apply(session: &Session, statements: &[Statement]) -> Result<(), Failure> {
    commit(session, statements, &[]).await.map_err(|f| *f.failure)
}

/// Runs the edits, then the schema changes.
pub async fn commit(
    session: &Session,
    edits: &[Statement],
    schema: &[SchemaRun],
) -> Result<(), CommitFailure> {
    commit_watched(session, edits, schema, &Watch::default()).await
}

/// The same, with someone looking on.
pub async fn commit_watched(
    session: &Session,
    edits: &[Statement],
    schema: &[SchemaRun],
    watch: &Watch,
) -> Result<(), CommitFailure> {
    session.takes(Want::Rows)?;
    if !schema.is_empty() {
        session.takes(Want::Tables)?;
    }
    session.driver().commit(edits, schema, watch).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(schema: Option<&str>) -> TableRef {
        TableRef { schema: schema.map(str::to_owned), name: "customers".into(), is_view: false }
    }

    fn set<'a>(column: &'a str, type_name: &'a str, value: Option<&'a str>) -> Assignment<'a> {
        Assignment { column, type_name, numeric: type_name == "integer", value, form: Form::Text }
    }

    #[test]
    fn bytes_go_in_as_bytes_not_as_the_letters_they_re_written_in() {
        let bytes = |shown| Assignment { form: Form::Bytes, ..set("body", "blob", Some(shown)) };
        let both = |d: Dialect, a: &[Assignment<'_>]| {
            [update(d, &table(None), a, &[id("7")]), insert(d, &table(None), a)]
        };
        for (d, shown, sql) in [
            (Dialect::Mysql, "0xDEADBEEF", "0xDEADBEEF"),
            (Dialect::Mysql, "0x5", "0x05"),
            (Dialect::Mysql, "0x", "''"),
            (Dialect::Sqlite, "X'DEADBEEF'", "X'DEADBEEF'"),
            (Dialect::Sqlite, "X''", "X''"),
        ] {
            let q = d.quote("body");
            let [changed, added] = both(d, &[bytes(shown), set("name", "text", Some("0xAB"))]);
            assert!(changed.sql.contains(&format!("SET {q} = {sql}, ")), "{}", changed.sql);
            assert!(changed.preview.contains(&format!("SET {q} = {sql}, ")), "{}", changed.preview);
            assert!(added.sql.ends_with(&format!("VALUES ({sql}, ?)")), "{}", added.sql);
            assert!(added.preview.ends_with(&format!("VALUES ({sql}, '0xAB');")), "{}", added.preview);
            // The letters beside them go in as letters, in their own place.
            assert_eq!(
                (&changed.params[..], &added.params[..]),
                (&["0xAB".into(), "7".into()][..], &["0xAB".into()][..])
            );
            // And so do the same ones, where they aren't said to be bytes.
            let [changed, added] = both(d, &[set("body", "blob", Some(shown))]);
            assert_eq!((changed.params[0].as_str(), added.params[0].as_str()), (shown, shown));
        }
        // PostgreSQL reads its own form from text.
        let [changed, added] =
            both(Dialect::Postgres, &[Assignment { type_name: "bytea", ..bytes("\\xab") }]);
        assert!(changed.sql.contains("\"body\" = CAST($1 AS bytea)"), "{}", changed.sql);
        assert_eq!((changed.params[0].as_str(), added.params[0].as_str()), ("\\xab", "\\xab"));
        // Anything that isn't bytes after all is only ever text.
        let odd = both(Dialect::Sqlite, &[bytes("X'AB' OR 1")]);
        assert!(odd.iter().all(|s| s.params[0] == "X'AB' OR 1"));
    }

    fn id(value: &str) -> KeyValue<'_> {
        KeyValue { column: "id", type_name: "integer", numeric: true, value: KeyPart::Text(value.into()) }
    }

    #[test]
    fn postgres_casts_every_value_to_its_column_type() {
        let s = update(
            Dialect::Postgres,
            &table(Some("public")),
            &[set("plan", "text", Some("growth")), set("tags", "jsonb", None)],
            &[id("7")],
        );
        assert_eq!(
            s.sql,
            "UPDATE \"public\".\"customers\" SET \"plan\" = CAST($1 AS text), \"tags\" = NULL \
             WHERE \"id\" = CAST($2 AS integer)"
        );
        assert_eq!(s.params, ["growth", "7"]);
        assert_eq!(
            s.preview,
            "UPDATE \"public\".\"customers\" SET \"plan\" = 'growth', \"tags\" = NULL WHERE \"id\" = 7;"
        );
    }

    #[test]
    fn postgres_lets_the_column_check_text_length_rather_than_cutting_it() {
        assert_eq!(pg_cast("character varying(10)"), "character varying");
        assert_eq!(pg_cast("character(2)"), "text");
        assert_eq!(pg_cast("character varying(20)[]"), "character varying[]");
        assert_eq!(pg_cast("numeric(10,2)"), "numeric(10,2)");
        assert_eq!(pg_cast("jsonb"), "jsonb");
        let s = update(
            Dialect::Postgres,
            &table(None),
            &[set("code", "character varying(4)", Some("ABCDE"))],
            &[id("7")],
        );
        assert!(
            s.sql.starts_with("UPDATE \"customers\" SET \"code\" = CAST($1 AS character varying) WHERE"),
            "{}",
            s.sql
        );
    }

    #[test]
    fn postgres_new_rows_and_keys_are_not_cut_to_their_column_length_either() {
        let s = insert(
            Dialect::Postgres,
            &table(None),
            &[
                set("code", "character varying(4)", Some("ABCDE")),
                set("country", "character(2)", Some("USA")),
            ],
        );
        assert_eq!(
            s.sql,
            "INSERT INTO \"customers\" (\"code\", \"country\") \
             VALUES (CAST($1 AS character varying), CAST($2 AS text))"
        );
        // A key cut short could find another row.
        let value = KeyPart::Text("USA".into());
        let key = KeyValue { column: "country", type_name: "character(2)", numeric: false, value };
        assert_eq!(
            delete(Dialect::Postgres, &table(None), &[key]).sql,
            "DELETE FROM \"customers\" WHERE \"country\" = CAST($1 AS text)"
        );
    }

    #[test]
    fn mysql_and_sqlite_bind_text_and_quote_their_own_way() {
        let s = update(
            Dialect::Mysql,
            &table(Some("app")),
            &[set("note", "text", Some("it's a \\ path"))],
            &[id("7")],
        );
        assert_eq!(s.sql, "UPDATE `app`.`customers` SET `note` = ? WHERE `id` = ?");
        assert_eq!(s.preview, "UPDATE `app`.`customers` SET `note` = 'it''s a \\\\ path' WHERE `id` = 7;");

        let s = update(Dialect::Sqlite, &table(None), &[set("note", "TEXT", Some("x"))], &[id("7")]);
        assert_eq!(s.sql, "UPDATE \"customers\" SET \"note\" = ? WHERE \"id\" = ?");
    }

    #[test]
    fn inserts_name_only_what_was_filled_in() {
        let s = insert(
            Dialect::Postgres,
            &table(Some("public")),
            &[set("email", "text", Some("ada@post.org")), set("tags", "jsonb", None)],
        );
        assert_eq!(
            s.sql,
            "INSERT INTO \"public\".\"customers\" (\"email\", \"tags\") VALUES (CAST($1 AS text), NULL)"
        );
        assert_eq!(s.params, ["ada@post.org"]);
        assert_eq!(
            s.preview,
            "INSERT INTO \"public\".\"customers\" (\"email\", \"tags\") VALUES ('ada@post.org', NULL);"
        );
        // Nothing filled in: every column takes its default.
        assert_eq!(
            insert(Dialect::Sqlite, &table(None), &[]).sql,
            "INSERT INTO \"customers\" DEFAULT VALUES"
        );
        assert_eq!(
            insert(Dialect::Mysql, &table(Some("app")), &[]).sql,
            "INSERT INTO `app`.`customers` () VALUES ()"
        );
    }

    #[test]
    fn deletes_find_their_row_by_key() {
        let s = delete(Dialect::Postgres, &table(Some("public")), &[id("7")]);
        assert_eq!(s.sql, "DELETE FROM \"public\".\"customers\" WHERE \"id\" = CAST($1 AS integer)");
        assert_eq!(s.preview, "DELETE FROM \"public\".\"customers\" WHERE \"id\" = 7;");
        assert_eq!(
            delete(Dialect::Mysql, &table(Some("app")), &[id("7")]).sql,
            "DELETE FROM `app`.`customers` WHERE `id` = ?"
        );
    }
}
