//! Changing a file: all of a commit lands or none of it, what's said to be saved is, and
//! what's written is what was asked for, of every type.

use super::*;
use crate::db::browse::{self, KeyPart, Row, Shape, TableInfo, TableRef};
use crate::db::bytes::Holds;
use crate::db::dialect::Dialect;
use crate::db::query::{self, Console, QueryError};
use crate::db::write::{self, Statement};
use crate::db::{Failure, Session, duckdb_driver};
use crate::workspace::{ChangeSet, NewCell};

pub(super) const D: Dialect = Dialect::Duckdb;

pub(super) const SHOP: &str = "
    CREATE TABLE plans (id INTEGER PRIMARY KEY, name VARCHAR NOT NULL UNIQUE, seats INTEGER CHECK (seats > 0));
    INSERT INTO plans VALUES (1, 'starter', 3), (2, 'growth', 10), (3, 'scale', NULL);";

/// A file open for changes, as a window has it, and a query tab on it.
pub(super) struct Open {
    pub(super) place: Place,
    pub(super) path: PathBuf,
    pub(super) session: Session,
    pub(super) tab: Console,
}

pub(super) async fn session(path: &Path) -> Session {
    Session::over(duckdb_driver::open(path, true).await.unwrap())
}

impl Open {
    pub(super) async fn of(name: &str, sql: &str) -> Self {
        let place = Place::new();
        let path = place.make(name, sql);
        let session = session(&path).await;
        let tab = session.console().await.unwrap();
        Self { place, path, session, tab }
    }

    pub(super) async fn table(&self, schema: &str, name: &str) -> (TableInfo, Shape) {
        let all = browse::tables(&self.session).await.unwrap();
        let there = |t: &TableInfo| t.table.name == name && t.table.schema.as_deref() == Some(schema);
        let info = all.into_iter().find(there).unwrap_or_else(|| panic!("no {schema}.{name}"));
        let shape = browse::shape(&self.session, &info.table, None).await.unwrap();
        (info, shape)
    }

    async fn page(&self, info: &TableInfo, shape: &Shape) -> Vec<Row> {
        browse::page(&self.session, &info.table, shape, 0, 1000, None).await.unwrap()
    }

    /// In the query tab, as the window runs it.
    pub(super) async fn run(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>, QueryError> {
        let out = query::run(&mut self.tab, sql, None).await?;
        self.tab.ran(sql, 1);
        let texts = |row: &Row| row.iter().map(|v| v.as_deref().map(str::to_owned)).collect();
        Ok(out.rows.iter().map(texts).collect())
    }

    /// One value, on a connection of its own: only what's committed.
    pub(super) fn one(&self, sql: &str) -> String {
        one(&engine::open(&self.path, true).unwrap().connect().unwrap(), sql).unwrap()
    }

    async fn commit(&self, changes: &ChangeSet) -> Result<(), Failure> {
        write::apply(&self.session, &statements(changes)).await
    }

    /// Everything let go, and what the file has then, opened afresh by DuckDB alone.
    pub(super) async fn after(self, sql: &str) -> String {
        self.tab.discard();
        self.session.close().await;
        drop(self.session);
        assert!(!engine::has(&self.path));
        afresh(&self.path, sql)
    }
}

pub(super) fn afresh(path: &Path, sql: &str) -> String {
    let sql = format!("SELECT CAST(({sql}) AS VARCHAR)");
    Connection::open(path).unwrap().query_row(&sql, [], |r| r.get::<_, String>(0)).unwrap()
}

fn statements(changes: &ChangeSet) -> Vec<Statement> {
    changes.statements(D).into_iter().flat_map(|t| t.statements).collect()
}

fn plain(sql: &str) -> Statement {
    Statement::alone(sql.into(), vec![], format!("{sql};"))
}

fn col(shape: &Shape, name: &str) -> usize {
    shape.columns.iter().position(|c| c.name == name).unwrap_or_else(|| panic!("no column {name}"))
}

/// Everything in the plans, in a line.
pub(super) const PLANS: &str =
    "SELECT string_agg(id || ' ' || name || ' ' || coalesce(seats, 0), ', ' ORDER BY id) FROM plans";
pub(super) const AS_THEY_WERE: &str = "1 starter 3, 2 growth 10, 3 scale 0";

// ---- All or nothing -----------------------------------------------------------------------

#[tokio::test]
async fn a_commit_lands_whole() {
    let file = Open::of("f.duckdb", SHOP).await;
    let (info, shape) = file.table("main", "plans").await;
    let rows = file.page(&info, &shape).await;
    let mut changes = ChangeSet::default();
    let key = |row: usize| shape.row_key(D, &rows[row]).unwrap();
    // Two rows swap a value that's unique, which no order of doing it alone would allow.
    changes.stage(&info, &shape, key(0), 1, Some("starter".into()), Some("growth 2".into()));
    changes.stage(&info, &shape, key(1), 1, Some("growth".into()), Some("starter".into()));
    changes.stage(&info, &shape, key(1), 2, Some("10".into()), None);
    changes.delete_row(&info, &shape, key(2), vec![]);
    let set = |text: &str| NewCell::Set(Some(text.into()));
    changes.add_row(&info, &shape, vec![set("9"), set("it's \"new\""), NewCell::Unset], vec![false; 3]);
    file.commit(&changes).await.unwrap();
    let now = "1 growth 2 3, 2 starter 0, 9 it's \"new\" 0";
    assert_eq!(file.one(PLANS), now, "at once, to everyone");
    assert_eq!(file.after(PLANS).await, now, "and in the file");
}

/// Whatever's wrong with one of them, none lands, wherever it comes, and the next commit isn't
/// held back by it.
#[tokio::test]
async fn a_commit_with_anything_wrong_in_it_changes_nothing() {
    let file = Open::of("f.duckdb", SHOP).await;
    let good = [
        "INSERT INTO plans VALUES (4, 'team', 5)",
        "UPDATE plans SET seats = 99 WHERE id = 1",
        "DELETE FROM plans WHERE id = 2",
    ];
    for (bad, says) in [
        ("INSERT INTO plans VALUES (1, 'again', 1)", "Duplicate key \"id: 1\""),
        ("UPDATE plans SET name = 'scale' WHERE id = 1", "Duplicate key \"name: scale\""),
        ("UPDATE plans SET name = NULL WHERE id = 1", "NOT NULL constraint failed"),
        ("UPDATE plans SET seats = -1 WHERE id = 1", "CHECK constraint failed"),
        ("UPDATE plans SET seats = CAST('many' AS INTEGER) WHERE id = 1", "Could not convert string 'many'"),
        ("UPDATE plans SET seats = 1 WHERE id = 77", "matched 0 rows, not 1"),
        ("UPDATE plans SET seats = 1", "rows, not 1"),
        ("DELETE FROM plans WHERE id = 77", "matched 0 rows, not 1"),
        ("UPDATE nowhere SET seats = 1", "nowhere does not exist"),
        ("UPDATE plans SET", "syntax error"),
        ("DELETE FROM plans WHERE id = 3; DELETE FROM plans WHERE id = 1", "Only one statement"),
    ] {
        for at in 0..=good.len() {
            let mut edits: Vec<_> = good.into_iter().map(plain).collect();
            edits.insert(at, plain(bad));
            let failed = write::apply(&file.session, &edits).await.unwrap_err();
            assert!(failed.message.contains(says), "{bad} at {at}: {failed:?}");
            let hint = failed.hint.unwrap();
            assert!(hint.contains("Nothing was committed") && hint.contains("still staged"), "{hint}");
            assert_eq!(file.one(PLANS), AS_THEY_WERE, "{bad} at {at}");
        }
    }
    write::apply(&file.session, &good.map(plain)).await.unwrap();
    assert_eq!(file.after(PLANS).await, "1 starter 99, 3 scale 0, 4 team 5");
}

/// The trap all of this is built round: a COMMIT of a transaction that has failed says it
/// worked, and keeps nothing.
#[test]
fn duckdb_says_yes_to_a_commit_that_keeps_nothing() {
    let place = Place::new();
    let conn = engine::open(&place.make("f.duckdb", SHOP), true).unwrap().connect().unwrap();
    let fail = || {
        conn.raw().execute_batch("BEGIN; INSERT INTO plans VALUES (4, 'team', 5)").unwrap();
        conn.raw().execute_batch("INSERT INTO plans VALUES (4, 'team', 5)").unwrap_err();
    };
    fail();
    assert!(conn.raw().execute_batch("COMMIT").is_ok(), "it says so now; the question can go");
    assert_eq!(one(&conn, PLANS).unwrap(), AS_THEY_WERE);
    // Asked first, it's told, and the connection is good for the next.
    fail();
    let said = conn.still_going().unwrap_err();
    assert_eq!(said.message, "Not committed: something before it in the transaction had failed");
    conn.still_going().unwrap();
    conn.commit("BEGIN TRANSACTION", &[plain("DELETE FROM plans WHERE id = 1")], &[]).unwrap();
    assert_eq!(one(&conn, "SELECT count(*) FROM plans").unwrap(), "2");
}

/// In a query tab it's a person's own COMMIT, whichever way they write it.
#[tokio::test]
async fn a_query_tab_isn_t_told_done_when_nothing_was_kept() {
    let mut file = Open::of("f.duckdb", SHOP).await;
    for commit in ["COMMIT", "commit;", "END", "-- all of it\nCOMMIT TRANSACTION;", "/* so */ end"] {
        file.run("BEGIN").await.unwrap();
        file.run("DELETE FROM plans").await.unwrap();
        file.run("SELECT nope FROM plans").await.unwrap_err();
        assert!(file.tab.held().transaction.is_some());
        let refused = file.run(commit).await.unwrap_err();
        let said = &refused.failure;
        assert_eq!(said.message, "Not committed: something before it in the transaction had failed");
        assert_eq!(
            said.hint.as_deref(),
            Some("DuckDB undid all of it then. Put that right, and run it again from BEGIN.")
        );
        assert!(refused.over && !refused.fixable, "{commit}");
        assert!(file.tab.held().transaction.is_none(), "{commit}: there's none open now");
        assert_eq!(file.run(PLANS).await.unwrap()[0][0].as_deref(), Some(AS_THEY_WERE));
    }
    // One that's fine is kept, and one of nothing says so.
    file.run("BEGIN").await.unwrap();
    file.run("DELETE FROM plans WHERE id = 1").await.unwrap();
    file.run("COMMIT").await.unwrap();
    assert_eq!(file.one("SELECT count(*) FROM plans"), "2");
    let none = file.run("COMMIT").await.unwrap_err();
    assert!(none.failure.message.contains("no transaction is active"), "{none:?}");
    // What only sounds like one runs as it is.
    file.run("SELECT 'commit' AS \"end\"").await.unwrap();
    assert_eq!(file.after("SELECT count(*) FROM plans").await, "2");
}

/// What a statement did is how many rows it changed, or that it's done: not the empty column
/// DuckDB gives for whether it was.
#[tokio::test]
async fn what_changes_something_gives_no_rows() {
    let mut file = Open::of("f.duckdb", SHOP).await;
    for (sql, changed) in [
        ("BEGIN", 0),
        ("CREATE TABLE q (i INTEGER)", 0),
        ("INSERT INTO q VALUES (1), (2)", 2),
        ("UPDATE q SET i = 5", 2),
        ("UPDATE q SET i = 5 WHERE i = 99", 0),
        ("ALTER TABLE q ADD COLUMN j INTEGER", 0),
        ("CREATE TABLE copied AS FROM q", 2),
        ("DELETE FROM q WHERE i = 5", 2),
        ("COMMENT ON TABLE q IS 'x'", 0),
        ("DROP TABLE q", 0),
        ("COMMIT", 0),
        ("CREATE SEQUENCE s", 0),
        ("CREATE MACRO m(a) AS a", 0),
        ("SET TimeZone = 'UTC'", 0),
        ("CHECKPOINT", 0),
    ] {
        let out = query::run(&mut file.tab, sql, None).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!((out.columns.len(), out.total, out.affected), (0, 0, changed), "{sql}: {out:?}");
    }
    for sql in [
        "INSERT INTO plans VALUES (4, 'team', 5) RETURNING id",
        "SELECT true AS \"Success\" WHERE false",
        "PRAGMA table_info('plans')",
    ] {
        assert!(!query::run(&mut file.tab, sql, None).await.unwrap().columns.is_empty(), "{sql}");
    }
}

/// Two transactions have the same new key, which DuckDB only finds as the second commits.
#[tokio::test]
async fn a_commit_that_fails_as_it_s_made_is_over_and_said() {
    let mut file = Open::of("f.duckdb", SHOP).await;
    file.run("BEGIN").await.unwrap();
    file.run("INSERT INTO plans VALUES (4, 'mine', 1)").await.unwrap();
    write::apply(&file.session, &[plain("INSERT INTO plans VALUES (4, 'theirs', 1)")]).await.unwrap();
    let refused = file.run("COMMIT").await.unwrap_err();
    assert!(refused.failure.message.contains("constraint violation"), "{refused:?}");
    assert!(refused.over && file.tab.held().transaction.is_none());
    assert_eq!(
        file.run("SELECT name FROM plans WHERE id = 4").await.unwrap()[0][0].as_deref(),
        Some("theirs")
    );
    assert_eq!(
        file.after("SELECT string_agg(name, ' ' ORDER BY id) FROM plans").await,
        "starter growth scale theirs"
    );
}

// ---- With others on the same file -----------------------------------------------------------

/// A query tab's open transaction has the row: DuckDB doesn't wait for it, so it's said who
/// has it, and once that's done with, the same commit lands.
#[tokio::test]
async fn a_row_a_query_tab_is_changing_says_so() {
    let mut file = Open::of("f.duckdb", SHOP).await;
    for (theirs, ours) in [
        ("UPDATE plans SET seats = 50 WHERE id = 1", "UPDATE plans SET seats = 60 WHERE id = 1"),
        ("DELETE FROM plans WHERE id = 2", "DELETE FROM plans WHERE id = 2"),
        // DuckDB writes a unique column's row anew, which mustn't bring back one that's deleted.
        ("DELETE FROM plans WHERE id = 2", "UPDATE plans SET name = 'new' WHERE id = 2"),
        ("UPDATE plans SET name = 'new' WHERE id = 2", "DELETE FROM plans WHERE id = 2"),
        ("ALTER TABLE plans ADD COLUMN more INTEGER", "UPDATE plans SET seats = 60 WHERE id = 3"),
    ] {
        file.run("BEGIN").await.unwrap();
        file.run(theirs).await.unwrap();
        let edits = [plain("UPDATE plans SET seats = 7 WHERE id = 3"), plain(ours)];
        let refused = write::apply(&file.session, &edits).await.expect_err(theirs);
        assert_eq!(
            refused.message, "Another tab or window has changed the same rows, and hasn't committed yet",
            "{theirs}, then {ours}: {refused:?}"
        );
        let hint = refused.hint.unwrap();
        assert!(hint.starts_with("Commit or roll back there first. While running "), "{hint}");
        assert!(hint.ends_with("Nothing was committed; your edits are still staged."), "{hint}");
        file.run("ROLLBACK").await.unwrap();
        assert_eq!(file.one(PLANS), AS_THEY_WERE);
    }
    write::apply(&file.session, &[plain("UPDATE plans SET seats = 60 WHERE id = 1")]).await.unwrap();
    assert_eq!(file.after("SELECT seats FROM plans WHERE id = 1").await, "60");
}

/// A row one of them changes and the other deletes is let through, and is gone after, whichever
/// commits first: as if the change had come before.
#[tokio::test]
async fn a_row_changed_here_and_deleted_there_is_gone() {
    const CHANGE: &str = "UPDATE plans SET seats = 50 WHERE id = 1";
    const DELETE: &str = "DELETE FROM plans WHERE id = 1";
    for (theirs, ours) in [(CHANGE, DELETE), (DELETE, CHANGE)] {
        let mut file = Open::of("f.duckdb", SHOP).await;
        file.run("BEGIN").await.unwrap();
        file.run(theirs).await.unwrap();
        write::apply(&file.session, &[plain(ours)]).await.unwrap();
        file.run("COMMIT").await.unwrap();
        assert_eq!(file.after(PLANS).await, "2 growth 10, 3 scale 0", "{theirs}, then {ours}");
    }
}

/// Two windows on one file share its engine: each sees what the other commits, neither
/// loses anything, and either can go first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_windows_change_one_file_and_lose_nothing() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t (who INTEGER, i INTEGER, PRIMARY KEY (who, i))");
    let (one, two) = (session(&path).await, session(&path).await);
    let edits = |who: i32, round: i32| -> Vec<Statement> {
        (0..20).map(|i| plain(&format!("INSERT INTO t VALUES ({who}, {})", round * 20 + i))).collect()
    };
    let work = async |session: &Session, who: i32| {
        for round in 0..25 {
            write::apply(session, &edits(who, round)).await.unwrap();
        }
    };
    tokio::join!(work(&one, 1), work(&two, 2));
    let count = async |session: &Session| {
        let mut tab = session.console().await.unwrap();
        query::run(&mut tab, "SELECT count(*) FROM t", None).await.unwrap().rows[0][0]
            .as_deref()
            .map(str::to_owned)
    };
    assert_eq!((count(&one).await.as_deref(), count(&two).await.as_deref()), (Some("1000"), Some("1000")));
    one.close().await;
    assert!(!others_can_change(&path), "the other still has it");
    write::apply(&two, &edits(3, 0)).await.unwrap();
    two.close().await;
    assert_eq!(place.files(), ["f.duckdb"]);
    assert_eq!(afresh(&path, "SELECT count(*) FROM t"), "1020");
}

// ---- Rows that point at others ----------------------------------------------------------------

#[tokio::test]
async fn a_row_others_point_at_says_why_it_can_t_be_changed() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE plans (id INTEGER PRIMARY KEY, code VARCHAR, tags VARCHAR[], seats INTEGER);
         CREATE INDEX plans_code ON plans (code);
         CREATE TABLE customers (id INTEGER PRIMARY KEY, plan INTEGER REFERENCES plans (id));
         INSERT INTO plans VALUES (1, 'a', ['x'], 3), (2, 'b', ['y'], 4);
         INSERT INTO customers VALUES (10, 1);",
    )
    .await;
    let says = async |edits: &[&str]| {
        let edits: Vec<_> = edits.iter().map(|sql| plain(sql)).collect();
        let refused = write::apply(&file.session, &edits).await.unwrap_err();
        assert_eq!(refused.message, "Rows in another table point at this one", "{refused:?}");
        refused.hint.unwrap()
    };
    for changed in ["id = 9", "code = 'z'", "tags = ['z']"] {
        let hint = says(&[&format!("UPDATE plans SET {changed} WHERE id = 1")]).await;
        let how = "DuckDB can't change a key, unique, indexed or list column of a row that others point at.";
        assert!(hint.starts_with(how) && hint.contains("Nothing was committed"), "{changed}: {hint}");
    }
    let hint = says(&["DELETE FROM plans WHERE id = 1"]).await;
    let how = "If they're deleted in this commit too, commit that first: DuckDB can't do both at once.";
    assert!(hint.starts_with(how), "{hint}");
    says(&["DELETE FROM customers WHERE id = 10", "DELETE FROM plans WHERE id = 1"]).await;
    // Another column of it can be, and a row nothing points at can be in any way.
    let free = [
        "UPDATE plans SET seats = 30 WHERE id = 1",
        "UPDATE plans SET id = 9, code = 'z', tags = ['z'] WHERE id = 2",
        "INSERT INTO plans VALUES (5, 'e', [], 1)",
        "INSERT INTO customers VALUES (11, 5)",
    ];
    write::apply(&file.session, &free.map(plain)).await.unwrap();
    // As it's told: one commit, then the other.
    for sql in ["DELETE FROM customers WHERE id = 10", "DELETE FROM plans WHERE id = 1"] {
        write::apply(&file.session, &[plain(sql)]).await.unwrap();
    }
    let missing = plain("INSERT INTO customers VALUES (12, 77)");
    let refused = write::apply(&file.session, &[missing]).await.unwrap_err();
    assert!(refused.message.contains("foreign key"), "{refused:?}");
    assert_eq!(file.after("SELECT string_agg(id, ' ' ORDER BY id) FROM plans").await, "5 9");
}

// ---- What's written is what was asked for --------------------------------------------------------

/// Every type DuckDB has at its ends: a cell set to NULL and then to the text it had holds the
/// value it did, not one that only prints alike. The types whose text doesn't say what the
/// value is are the ones that can't be edited, and only those.
#[tokio::test(flavor = "multi_thread")]
async fn every_type_is_written_back_as_it_was() {
    // DuckDB can't read back what it prints for the last of the times with a zone.
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE had AS SELECT row_number() OVER () AS k, t.* FROM test_all_types() t;
         UPDATE had SET timestamp_tz = NULL, timestamptz_array = NULL WHERE k = 2;
         ALTER TABLE had ADD COLUMN v VARIANT; ALTER TABLE had ADD COLUMN by_name MAP(VARCHAR, INTEGER);
         ALTER TABLE had ADD COLUMN deep STRUCT(a STRUCT(b INTEGER[], c VARCHAR), \"d e\" DATE)[];
         ALTER TABLE had ADD COLUMN mixed STRUCT(u UNION(n INTEGER, t VARCHAR));
         UPDATE had SET v = 5::VARIANT, by_name = MAP {'a, b': 1, 'it''s': NULL},
             deep = [{'a': {'b': [1, NULL], 'c': 'x, y'}, 'd e': '2026-12-26'}, NULL],
             mixed = {'u': union_value(n := 5)} WHERE k = 1;
         CREATE TABLE has AS FROM had;
         ALTER TABLE has ADD PRIMARY KEY (k);",
    )
    .await;
    let (info, shape) = file.table("main", "has").await;
    let rows = file.page(&info, &shape).await;
    assert!(rows.len() == 3 && shape.columns.len() > 50, "{}", shape.columns.len());
    let mixed: Vec<&str> =
        shape.columns.iter().filter(|c| D.mixes_types(&c.type_name)).map(|c| c.name.as_str()).collect();
    assert_eq!(mixed, ["union", "v", "mixed"]);
    let text = |row: &Row, at: usize| row[at].as_deref().map(str::to_owned);
    for step in ["out", "back"] {
        let mut changes = ChangeSet::default();
        for row in &rows {
            let key = shape.row_key(D, row).unwrap();
            for (at, column) in shape.columns.iter().enumerate().filter(|(_, c)| c.name != "k") {
                let Some(had) = text(row, at) else { continue };
                if D.mixes_types(&column.type_name) {
                    continue;
                }
                let typed = D.typed(column, Holds::from(None), &had);
                let typed = typed.unwrap_or_else(|why| panic!("{}: {why}", column.name));
                assert_eq!(typed.text, had, "{}: typed as it's shown, it's shown the same", column.name);
                let (from, to) = if step == "out" { (Some(typed), None) } else { (None, Some(typed)) };
                changes.stage(&info, &shape, key.clone(), at, from, to);
            }
        }
        assert!(changes.count() > 90, "{}", changes.count());
        file.commit(&changes).await.unwrap_or_else(|f| panic!("{step}: {f:?}"));
    }
    for column in &shape.columns {
        let c = D.quote(&column.name);
        let differ = file.one(&format!(
            "SELECT count(*) FROM had JOIN has USING (k) \
             WHERE had.{c} IS DISTINCT FROM has.{c} OR typeof(had.{c}) <> typeof(has.{c})"
        ));
        assert_eq!(differ, "0", "{} {}", column.name, column.type_name);
    }
    // Why the mixed ones can't be: the number 5 comes back as the text 5, and looks the same.
    let found = file
        .one("SELECT union_tag(CAST(CAST(union_value(n := 5) AS VARCHAR) AS UNION(n INTEGER, t VARCHAR)))");
    assert_eq!(found, "t", "it keeps the number now; those can be edited");
}

/// What's written there is checked by DuckDB, and what doesn't fit is refused, not bent.
#[tokio::test]
async fn a_value_that_isn_t_one_of_its_type_is_refused() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TYPE mood AS ENUM ('happy', 'so-so');
         CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, small TINYINT, u UUID, d DATE, j JSON, feels mood,
             list INTEGER[], price DECIMAL(6, 2), yes BOOLEAN);
         INSERT INTO t (id, n) VALUES (1, 1);",
    )
    .await;
    let (info, shape) = file.table("main", "t").await;
    for (column, typed) in [
        ("n", "ten"),
        ("n", ""),
        ("n", "99999999999"),
        ("small", "300"),
        ("u", "not-a-uuid"),
        ("d", "2026-02-30"),
        ("j", "{\"a\": "),
        ("feels", "furious"),
        ("list", "[1, two]"),
        ("price", "123456.78"),
        ("yes", "perhaps"),
    ] {
        let mut changes = ChangeSet::default();
        let key = vec![KeyPart::Text("1".into())];
        changes.stage(&info, &shape, key, col(&shape, column), None, Some(typed.into()));
        let refused = file.commit(&changes).await.expect_err(&format!("{column} took {typed:?}"));
        assert!(refused.hint.unwrap().contains("Nothing was committed"), "{column}: {typed}");
    }
    assert_eq!(file.one("SELECT count(*) FROM t WHERE n = 1 AND COLUMNS(* EXCLUDE (id, n)) IS NULL"), "1");
}

/// Bytes show as DuckDB prints them, letters with `\xAB` among them, and can be typed so or as
/// hex: each of the 256, and what looks like neither is refused.
#[tokio::test]
async fn bytes_are_typed_as_they_re_shown_or_as_hex() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, b BLOB, words VARCHAR);
         INSERT INTO t SELECT i, unhex(printf('%02X', i)), 'x' FROM range(256) r(i);
         INSERT INTO t VALUES (256, unhex('00FF2741225C78'), 'x'), (257, ''::BLOB, 'x');",
    )
    .await;
    let (info, shape) = file.table("main", "t").await;
    let rows = file.page(&info, &shape).await;
    let (b, words) = (&shape.columns[1], &shape.columns[2]);
    let typed = |text: &str| D.typed(b, Holds::from(None), text).map(|v| v.text);
    let mut hex = ChangeSet::default();
    for row in &rows {
        let (id, shown) = (row[0].as_deref().unwrap(), row[1].as_deref().unwrap());
        assert_eq!(typed(shown).as_deref(), Ok(shown), "{id}");
        let digits = file.one(&format!("SELECT hex(b) FROM t WHERE id = {id}"));
        for written in [format!("0x{digits}"), format!("0X{}", digits.to_lowercase())] {
            assert_eq!(typed(&written).as_deref(), Ok(shown), "{id}: {written}");
        }
        // The same letters, in a column for text, stay letters.
        let letters = D.typed(words, Holds::from(None), shown).unwrap();
        let key = shape.row_key(D, row).unwrap();
        hex.stage(&info, &shape, key, 2, Some("x".into()), Some(letters));
    }
    file.commit(&hex).await.unwrap();
    assert_eq!(file.one("SELECT count(*) FROM t WHERE words = CAST(b AS VARCHAR)"), "258");

    // Each row takes the bytes of the next but one.
    let mut around = ChangeSet::default();
    for (at, row) in rows.iter().enumerate() {
        let next = rows[(at + 2) % rows.len()][1].as_deref().unwrap();
        let value = D.typed(b, Holds::from(None), next).unwrap();
        around.stage(&info, &shape, shape.row_key(D, row).unwrap(), 1, None, Some(value));
    }
    file.commit(&around).await.unwrap();
    assert_eq!(file.one("SELECT count(*) FROM t WHERE id < 254 AND hex(b) = printf('%02X', id + 2)"), "254");
    assert_eq!(file.one("SELECT hex(b) || ' ' || octet_length(b) FROM t WHERE id = 254"), "00FF2741225C78 7");
    assert_eq!(file.one("SELECT octet_length(b) FROM t WHERE id = 255"), "0");

    for not in ["é", "\\", "\\x", "\\xA", "\\xZZ", "a\\b", "0xABC", "0x1"] {
        assert!(typed(not).is_err(), "{not:?}: {:?}", typed(not));
        // As DuckDB would, but for hex left at half a byte, which it'd take for letters.
        let asked = format!("SELECT CAST({} AS BLOB)", D.text_literal(not));
        let conn = engine::open(&file.path, true).unwrap().connect().unwrap();
        assert_eq!(one(&conn, &asked).is_ok(), not.starts_with("0x"), "{not:?}");
    }
    assert_eq!(typed("0xAZ").as_deref(), Ok("0xAZ"), "letters, as DuckDB has it");
}

/// A row is found by its key, of whatever type, and only that one is changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_is_found_by_a_key_of_any_type() {
    let keys = [
        (
            "VARCHAR",
            "VALUES ('a'), ('A'), ('a '), (' a'), (''), ('it''s'), ('a' || chr(10)), ('a' || chr(0)), ('é'), ('e' || chr(769)), ('1'), ('01'), ('NULL')",
        ),
        (
            "BLOB",
            "VALUES (''::BLOB), ('a'::BLOB), ('\\x00'::BLOB), ('\\x00\\x00'::BLOB), ('\\xFF'::BLOB), ('0xFF'::BLOB), ('\\x5Cx00'::BLOB)",
        ),
        (
            "DOUBLE",
            "VALUES (0.1::DOUBLE), (0.1::DOUBLE + 0.2::DOUBLE), (0.3), (1e300), (5e-324), ('inf'), ('-inf'), (1::DOUBLE / 3)",
        ),
        ("FLOAT", "VALUES (0.1), (16777216), (3.4028235e38), (1.1754944e-38), ('inf'), (0.33333334)"),
        ("DECIMAL(38, 10)", "VALUES (0.1), (1), (12345678901234567890.0123456789), (-1)"),
        ("HUGEINT", "VALUES (0), (170141183460469231731687303715884105727), (-1)"),
        ("UBIGINT", "VALUES (0), (18446744073709551615)"),
        ("BOOLEAN", "VALUES (true), (false)"),
        ("DATE", "VALUES ('2026-12-26'), ('0044-03-15 (BC)'), ('9999-12-31')"),
        ("TIME", "VALUES ('00:00:00'), ('23:59:59.999999')"),
        ("TIMESTAMP", "VALUES ('2026-12-26 10:00:00'), ('2026-12-26 10:00:00.000001')"),
        ("TIMESTAMP_NS", "VALUES ('2026-12-26 10:00:00.000000001'), ('2026-12-26 10:00:00.000000002')"),
        ("TIMESTAMPTZ", "VALUES ('2026-12-26 10:00:00+00'), ('2026-12-26 10:00:00+05:30')"),
        ("UUID", "VALUES ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'), ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a12')"),
        ("ENUM ('happy', 'Happy', 'so, so')", "VALUES ('happy'), ('Happy'), ('so, so')"),
    ];
    let mut make = String::new();
    for (i, (kind, values)) in keys.iter().enumerate() {
        make.push_str(&format!(
            "CREATE TABLE k{i} (k {kind} PRIMARY KEY, n INTEGER);
             INSERT INTO k{i} SELECT v::{kind}, 0 FROM ({values}) t(v);"
        ));
    }
    make.push_str(
        "CREATE TABLE both_of (a VARCHAR, b INTEGER, n INTEGER, PRIMARY KEY (a, b));
         INSERT INTO both_of VALUES ('x', 1, 0), ('x', 2, 0), ('y', 1, 0);",
    );
    let file = Open::of("f.duckdb", &make).await;
    let tables = (0..keys.len()).map(|i| (format!("k{i}"), keys[i].0)).chain([("both_of".into(), "both")]);
    for (name, kind) in tables {
        let (info, shape) = file.table("main", &name).await;
        let rows = file.page(&info, &shape).await;
        assert!(rows.len() > 1 && shape.read_only.is_none(), "{kind}: {:?}", shape.read_only);
        let n = col(&shape, "n");
        // One at a time, so that one that changed another row would be seen.
        for (at, row) in rows.iter().enumerate() {
            let mut changes = ChangeSet::default();
            let key = shape.row_key(D, row).unwrap();
            changes.stage(&info, &shape, key, n, Some("0".into()), Some((at + 1).to_string().into()));
            file.commit(&changes).await.unwrap_or_else(|f| panic!("{kind}: {row:?}: {f:?}"));
        }
        let now = file.page(&info, &shape).await;
        for (at, (was, now)) in rows.iter().zip(&now).enumerate() {
            assert_eq!(was[0], now[0], "{kind}");
            assert_eq!(now[n].as_deref(), Some((at + 1).to_string().as_str()), "{kind}: {:?}", was[0]);
        }
        // And gone by it: all but the first.
        let mut changes = ChangeSet::default();
        for row in &rows[1..] {
            changes.delete_row(&info, &shape, shape.row_key(D, row).unwrap(), vec![]);
        }
        file.commit(&changes).await.unwrap_or_else(|f| panic!("{kind}: {f:?}"));
        let left = file.page(&info, &shape).await;
        assert_eq!((left.len(), &left[0][0]), (1, &rows[0][0]), "{kind}");
    }
}

/// Text goes in as it is, however long and whatever's in it, and so does what looks like SQL.
#[tokio::test]
async fn text_is_kept_to_the_letter() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v VARCHAR, short VARCHAR(3)); INSERT INTO t VALUES (1, '', '');",
    )
    .await;
    let (info, shape) = file.table("main", "t").await;
    let long = "né 😀 ".repeat(600_000);
    for text in [
        "a\0b\0",
        "'; DROP TABLE t; --",
        "$1",
        "NULL",
        " lead and trail ",
        "tab\tline\r\nend\n",
        "\\x41 \\n",
        "\u{feff}\u{202e}bidi",
        long.as_str(),
    ] {
        let mut changes = ChangeSet::default();
        changes.stage(&info, &shape, vec![KeyPart::Text("1".into())], 1, None, Some(text.into()));
        file.commit(&changes).await.unwrap();
        let conn = engine::open(&file.path, true).unwrap().connect().unwrap();
        let kept: String = conn.raw().query_row("SELECT v FROM t", [], |r| r.get(0)).unwrap();
        assert!(kept == text, "{:?} became {:?}", &text[..text.len().min(40)], kept.get(..40));
    }
    // DuckDB takes a length and doesn't keep to it, so nothing's cut.
    let mut changes = ChangeSet::default();
    changes.stage(&info, &shape, vec![KeyPart::Text("1".into())], 2, None, Some("longer".into()));
    file.commit(&changes).await.unwrap();
    assert_eq!(file.one("SELECT short FROM t"), "longer");
}

/// A new row's columns left alone are DuckDB's to fill: a default, a sequence, one it works out.
#[tokio::test]
async fn what_s_left_alone_in_a_new_row_is_filled_in() {
    let file = Open::of(
        "f.duckdb",
        "CREATE SEQUENCE ids START 5;
         CREATE TABLE t (id INTEGER PRIMARY KEY DEFAULT nextval('ids'), name VARCHAR DEFAULT 'none',
             price INTEGER DEFAULT 2, twice INTEGER GENERATED ALWAYS AS (price * 2), day DATE DEFAULT current_date);",
    )
    .await;
    let (info, shape) = file.table("main", "t").await;
    let mut changes = ChangeSet::default();
    let blank = || vec![NewCell::Unset; shape.columns.len()];
    changes.add_row(&info, &shape, blank(), vec![false; shape.columns.len()]);
    let mut named = blank();
    named[col(&shape, "name")] = NewCell::Set(Some("second".into()));
    named[col(&shape, "price")] = NewCell::Set(None);
    changes.add_row(&info, &shape, named, vec![false; shape.columns.len()]);
    let previews: Vec<_> = statements(&changes).into_iter().map(|s| s.preview).collect();
    assert_eq!(
        previews[0],
        "INSERT INTO main.t DEFAULT VALUES;".replace("main.t", &D.qualified(&info.table))
    );
    file.commit(&changes).await.unwrap();
    let all = "SELECT string_agg(concat_ws(' ', id, name, price, twice, day = current_date), ', ' ORDER BY id) FROM t";
    assert_eq!(file.after(all).await, "5 none 2 4 true, 6 second true");
}

/// What the preview shows does what the commit does, if someone runs it by hand.
#[tokio::test]
async fn the_preview_does_the_same() {
    let make = "CREATE TABLE t (id INTEGER PRIMARY KEY, b BLOB, f FLOAT, l VARCHAR[], s STRUCT(a INTEGER), v VARCHAR);
        INSERT INTO t VALUES (1, 'x', 1, [], {'a': 1}, 'v'), (2, 'x', 1, [], {'a': 1}, 'v');";
    let mut file = Open::of("f.duckdb", make).await;
    let (info, shape) = file.table("main", "t").await;
    let mut changes = ChangeSet::default();
    let one = vec![KeyPart::Text("1".into())];
    for (name, typed) in
        [("b", "\\x00it"), ("f", "0.1"), ("l", "[a, 'b, c', NULL]"), ("s", "{'a': 7}"), ("v", "it's\n\\")]
    {
        let at = col(&shape, name);
        let value = D.typed(&shape.columns[at], Holds::from(None), typed).unwrap();
        changes.stage(&info, &shape, one.clone(), at, None, Some(value));
    }
    file.commit(&changes).await.unwrap();
    for statement in statements(&changes) {
        file.run(&statement.preview.replace("= 1;", "= 2;")).await.unwrap();
    }
    assert_eq!(file.one("SELECT count(*) FROM (SELECT DISTINCT * EXCLUDE (id) FROM t)"), "1");
}

// ---- Names that could be two things ------------------------------------------------------------------

/// `sales.duckdb` with a schema `sales`, and files named as DuckDB's own schemas are: an edit
/// is of the table it's staged on.
#[tokio::test]
async fn a_file_named_as_its_schema_is_changed_where_it_says() {
    for (file, schema) in [
        ("sales.duckdb", "sales"),
        ("main.duckdb", "main"),
        ("Odd 'One'.db", "Odd 'One'"),
        // A name Windows doesn't allow.
        #[cfg(not(windows))]
        ("Odd \"One\".db", "Odd \"One\""),
    ] {
        let quoted = D.quote(schema);
        let make = format!(
            "CREATE SCHEMA IF NOT EXISTS {quoted}; CREATE TABLE {quoted}.t (id INTEGER PRIMARY KEY, v VARCHAR);
             INSERT INTO {quoted}.t VALUES (1, 'a'), (2, 'b'); CREATE SCHEMA other;
             CREATE TABLE other.t AS FROM {quoted}.t;"
        );
        // As it's made, the name could be either; so with the file's own name before it.
        let place = Place::new();
        let path = place.at(file);
        let conn = Connection::open(&path).unwrap();
        let catalog: String = conn.query_row("SELECT current_database()", [], |r| r.get(0)).unwrap();
        let make = make.replace(&format!("{quoted}.t"), &format!("{}.{quoted}.t", D.quote(&catalog)));
        let make = make.replace("EXISTS ", &format!("EXISTS {}.", D.quote(&catalog)));
        conn.execute_batch(&make).unwrap_or_else(|e| panic!("{file}: {make}: {e}"));
        drop(conn);
        let session = session(&path).await;
        let table = TableRef { schema: Some(schema.into()), name: "t".into(), is_view: false };
        let info = browse::tables(&session).await.unwrap().into_iter().find(|t| t.table == table).unwrap();
        let shape = browse::shape(&session, &table, None).await.unwrap();
        let mut changes = ChangeSet::default();
        changes.stage(&info, &shape, vec![KeyPart::Text("1".into())], 1, Some("a".into()), Some("z".into()));
        changes.delete_row(&info, &shape, vec![KeyPart::Text("2".into())], vec![]);
        write::apply(&session, &statements(&changes)).await.unwrap_or_else(|f| panic!("{file}: {f:?}"));
        session.close().await;
        let of = |table: String| {
            afresh(&path, &format!("SELECT string_agg(id || v, ' ' ORDER BY id) FROM {table}"))
        };
        assert_eq!(of(format!("{}.{quoted}.t", D.quote(&catalog))), "1z", "{file}");
        assert_eq!(of(format!("{}.other.t", D.quote(&catalog))), "1a 2b", "{file}: the other's as it was");
    }
}

// ---- The file, after ----------------------------------------------------------------------------------

/// The app dies right after a commit, with nothing closed: the rows are there, and what
/// hadn't been committed isn't.
#[test]
fn a_crash_right_after_a_commit_loses_nothing() {
    let place = Place::new();
    let path = place.make("f.duckdb", SHOP);
    assert_eq!(others_say("commit and crash", &path), "committed");
    // Read-only first, which doesn't write them down in the file either.
    let conn = reading(&path);
    let now = "1 starter 99, 2 growth 10, 4 team 5";
    assert_eq!(one(&conn, PLANS).unwrap(), now);
    drop(conn);
    let conn = engine::open(&path, true).unwrap().connect().unwrap();
    assert_eq!(one(&conn, PLANS).unwrap(), now);
    conn.commit("BEGIN TRANSACTION", &[plain("DELETE FROM plans WHERE id = 1")], &[]).unwrap();
    drop(conn);
    assert_eq!(place.files(), ["f.duckdb"], "closed well, it's all in the one file");
    assert_eq!(afresh(&path, PLANS), "2 growth 10, 4 team 5");
}

/// Closed with a query tab in the middle of a transaction: what was committed is kept, what
/// wasn't isn't, and nothing's left beside the file.
#[tokio::test]
async fn closing_keeps_what_was_committed_and_nothing_else() {
    let mut file = Open::of("f.duckdb", SHOP).await;
    write::apply(&file.session, &[plain("UPDATE plans SET seats = 4 WHERE id = 1")]).await.unwrap();
    file.run("BEGIN").await.unwrap();
    file.run("DELETE FROM plans").await.unwrap();
    let Open { place, path, session, tab } = file;
    session.close().await;
    assert!(engine::has(&path), "the tab's connection still has it");
    tab.discard();
    assert_eq!(place.files(), ["f.duckdb"]);
    assert_eq!(afresh(&path, PLANS), "1 starter 4, 2 growth 10, 3 scale 0");
}

/// One an older DuckDB made, edited here, stays one it can open.
#[tokio::test]
async fn an_older_file_stays_one_after_edits() {
    let place = Place::new();
    let path = place.at("old.duckdb");
    let config = duckdb::Config::default().with("storage_compatibility_version", "v1.0.0").unwrap();
    engine::register_pieces().unwrap();
    Connection::open_with_flags(&path, config).unwrap().execute_batch(SHOP).unwrap();
    let version = || {
        let sql = "SELECT tags['storage_version'] FROM duckdb_databases() WHERE NOT internal";
        one(&reading(&path), sql).unwrap()
    };
    let made = version();
    assert!(made.starts_with("v1.0.0"), "{made}");
    let session = session(&path).await;
    write::apply(&session, &[plain("UPDATE plans SET seats = 4 WHERE id = 1")]).await.unwrap();
    session.close().await;
    assert_eq!(version(), made);
    assert_eq!(afresh(&path, "SELECT seats FROM plans WHERE id = 1"), "4");
}

/// Reading a file open for changes, however much of it, changes nothing: the browsing side's
/// transactions can't.
#[tokio::test]
async fn the_side_that_reads_can_t_change_a_file_open_for_changes() {
    let file = Open::of("f.duckdb", SHOP).await;
    let reader = file.session.read_only();
    let driver = reader.as_session().driver();
    let refused = driver
        .commit(&[plain("DELETE FROM plans WHERE id = 1")], &[], &write::Watch::default())
        .await
        .unwrap_err()
        .failure;
    assert!(refused.message.contains("read-only"), "{refused:?}");
    for sql in ["DELETE FROM plans", "DROP TABLE plans", "WITH g AS (DELETE FROM plans RETURNING id) FROM g"]
    {
        assert!(driver.lookup(sql.into()).await.is_err(), "{sql}");
        assert!(driver.value(sql.into(), vec![], 10).await.is_err(), "{sql}");
        assert!(driver.count(sql.into(), &Stop::new(), None).await.is_err(), "{sql}");
    }
    reader.close().await;
    assert_eq!(file.after(PLANS).await, AS_THEY_WERE);
}

// ---- Opening it the other way ----------------------------------------------------------------------------

/// Read-only's unticked as the window that had it turns back to its connection, whose session
/// is still closing: it's waited for, not said to be another window's.
#[test]
fn a_file_still_closing_is_waited_for() {
    let place = Place::new();
    let path = place.make("f.duckdb", SHOP);
    for change in [true, false] {
        let held = engine::open(&path, !change).unwrap();
        let closing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
        });
        let opened = engine::open(&path, change).unwrap_or_else(|f| panic!("{f:?}"));
        assert_eq!(opened.can_change(), change);
        closing.join().unwrap();
    }
    assert!(!engine::has(&path));
}

/// Many opening and closing it both ways at once: each has it as asked or is told, and the
/// rows are all there after.
#[test]
fn opening_both_ways_at_once_never_harms_it() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t (who INTEGER, i INTEGER)");
    let added: usize = std::thread::scope(|s| {
        let work = |who: usize| {
            let path = &path;
            move || {
                let mut added = 0;
                for i in 0..30 {
                    let change = (who + i).is_multiple_of(2);
                    let Ok(held) = engine::open(path, change) else { continue };
                    assert_eq!(held.can_change(), change);
                    let conn = held.connect().unwrap();
                    let done = conn.raw().execute_batch(&format!("INSERT INTO t VALUES ({who}, {i})"));
                    assert_eq!(done.is_ok(), change);
                    added += usize::from(change);
                }
                added
            }
        };
        let all: Vec<_> = (0..6).map(|who| s.spawn(work(who))).collect();
        all.into_iter().map(|w| w.join().unwrap()).sum()
    });
    assert!(added > 0 && !engine::has(&path));
    assert_eq!(afresh(&path, "SELECT count(DISTINCT (who, i)) FROM t"), added.to_string());
}

/// A type of thousands of names is written out whole in each edit, which still lands in time.
#[tokio::test]
async fn an_enum_of_thousands_is_edited() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TYPE names AS ENUM (SELECT 'name ' || n FROM range(20000) t(n));
         CREATE TABLE t (id INTEGER PRIMARY KEY, named names);
         INSERT INTO t SELECT n, 'name 1' FROM range(10) t(n);",
    )
    .await;
    let (info, shape) = file.table("main", "t").await;
    let mut changes = ChangeSet::default();
    for id in 0..10 {
        let key = vec![KeyPart::Text(id.to_string())];
        changes.stage(&info, &shape, key, 1, None, Some(format!("name {}", 19_999 - id).as_str().into()));
    }
    let started = Instant::now();
    file.commit(&changes).await.unwrap();
    assert!(started.elapsed() < PROMPTLY, "{:?}", started.elapsed());
    assert_eq!(file.after("SELECT count(DISTINCT named) || max(named) FROM t").await, "10name 19999");
}

/// A file, or a folder, that this account may not write in: said, with what it had kept.
#[cfg(unix)]
#[tokio::test]
async fn one_that_can_t_be_written_says_so_and_keeps_what_it_had() {
    use std::os::unix::fs::PermissionsExt as _;
    let place = Place::new();
    let path = place.make("sales.duckdb", SHOP);
    let may = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    may(&path, 0o444);
    if std::fs::File::options().append(true).open(&path).is_ok() {
        return; // Run by one who may write anywhere.
    }
    let refused = engine::open(&path, true).err().unwrap();
    assert_eq!(refused.message, "You may read sales.duckdb, but not change it");
    assert_eq!(refused.hint.as_deref(), Some("Tick Read-only to open it, or change its permissions."));
    assert_eq!(one(&reading(&path), "SELECT count(*) FROM plans"), Ok("3".into()));
    may(&path, 0o644);
    // DuckDB writes beside the file first, which it finds it can't as it commits.
    may(place.0.path(), 0o555);
    let session = session(&path).await;
    for _ in 0..2 {
        let edit = plain("UPDATE plans SET seats = 4 WHERE id = 1");
        let failed = write::apply(&session, &[edit]).await.unwrap_err();
        assert!(failed.message.contains("Permission denied"), "{failed:?}");
        assert_eq!(failed.hint.as_deref(), Some("Nothing was committed; your edits are still staged."));
        let conn = engine::open(&path, true).unwrap().connect().unwrap();
        assert_eq!(one(&conn, PLANS).unwrap(), AS_THEY_WERE);
    }
    may(place.0.path(), 0o755);
    write::apply(&session, &[plain("UPDATE plans SET seats = 4 WHERE id = 1")]).await.unwrap();
    session.close().await;
    assert_eq!(afresh(&path, "SELECT seats FROM plans WHERE id = 1"), "4");
}
