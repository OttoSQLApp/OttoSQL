//! Changing the tables themselves: what's staged is made and stays made, whenever the
//! computer stops; what DuckDB won't do is said first, and is still so of the DuckDB here;
//! and what it takes to its own harm never reaches it.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::changing::{D, Open, SHOP};
use super::*;
use crate::db::alter::{
    self, Alter, ColumnRef, Level, NewCheck, NewColumn, NewIndex, NewKey, NewTable, Probe,
};
use crate::db::browse::{KeyPart, TableInfo, TableRef};
use crate::db::structure::{Structure, structure};
use crate::db::tables::TableAction;
use crate::db::write::{self, SchemaRun};
use crate::db::{Failure, Session};
use crate::workspace::{ChangeSet, NewCell};

/// Everything a file is, in lines: its tables, indexes, sequences and views, and what's in the
/// tables.
fn whole(conn: &Connection) -> Vec<String> {
    let lines = |sql: &str| -> Vec<String> {
        let mut statement = conn.prepare(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let rows = statement.query_map([], |r| r.get::<_, String>(0)).unwrap();
        rows.map(|r| r.unwrap_or_else(|e| panic!("{sql}: {e}"))).collect()
    };
    let mut out = lines(
        "SELECT sql || coalesce(' -- ' || comment, '') FROM duckdb_tables() UNION ALL \
         SELECT sql FROM duckdb_indexes() UNION ALL SELECT sql FROM duckdb_views() WHERE NOT internal \
         UNION ALL SELECT sequence_name FROM duckdb_sequences() \
         UNION ALL SELECT table_name || '.' || column_name || ' -- ' || comment FROM duckdb_columns() \
         WHERE comment IS NOT NULL AND NOT internal ORDER BY 1",
    );
    let named = |column: &str| format!("'\"' || replace({column}, '\"', '\"\"') || '\"'");
    let names = ["database_name", "schema_name", "table_name"].map(named).join(" || '.' || ");
    for table in lines(&format!("SELECT {names} FROM duckdb_tables() ORDER BY 1")) {
        let rows = lines(&format!("SELECT CAST(t AS VARCHAR) FROM {table} t ORDER BY 1"));
        out.extend(rows.into_iter().map(|row| format!("{table}: {row}")));
    }
    out
}

impl Open {
    /// The file as it would be found had the computer stopped now: it and its log, copied, and
    /// opened by DuckDB alone. Nobody can read an open one on Windows.
    #[cfg(not(windows))]
    fn after_a_crash(&self) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let copy = dir.path().join(self.path.file_name().unwrap());
        std::fs::copy(&self.path, &copy).unwrap();
        let log = |path: &Path| PathBuf::from(format!("{}.wal", path.display()));
        if log(&self.path).exists() {
            std::fs::copy(log(&self.path), log(&copy)).unwrap();
        }
        whole(&Connection::open(&copy).unwrap_or_else(|e| panic!("it doesn't open again: {e}")))
    }

    /// What it is now, which is what it would be after a crash.
    fn sound(&self) -> Vec<String> {
        let now = whole(engine::open(&self.path, true).unwrap().connect().unwrap().raw());
        #[cfg(not(windows))]
        assert_eq!(self.after_a_crash(), now, "it comes back otherwise after a crash");
        now
    }

    async fn known(&self, name: &str) -> (TableInfo, Arc<Structure>) {
        let (schema, name) = name.split_once('.').unwrap_or(("main", name));
        let (info, _) = self.table(schema, name).await;
        let s = structure(&self.session, &info.table).await.unwrap();
        (info, Arc::new(s))
    }

    async fn staged(&self, name: &str, edit: impl FnOnce(&mut Alter)) -> ChangeSet {
        let (info, s) = self.known(name).await;
        let mut changes = ChangeSet::default();
        changes.edit_alter(&info, &s, true, edit);
        changes
    }

    /// Changes a table as the app does: what's staged is checked, then made, and lasts.
    async fn alter(&self, name: &str, edit: impl FnOnce(&mut Alter)) -> Vec<String> {
        let changes = self.staged(name, edit).await;
        assert_eq!(stopped(&changes, &self.session), Vec::<String>::new(), "it isn't let through");
        make(&self.session, &changes).await.unwrap_or_else(|f| panic!("{f:?}"));
        self.sound()
    }

    async fn act(&self, name: &str, action: TableAction) -> Result<Vec<String>, Failure> {
        let (info, _) = self.known(name).await;
        let mut changes = ChangeSet::default();
        changes.stage_action(&info, action);
        make(&self.session, &changes).await.map(|()| self.sound())
    }

    /// The structure, in words: each column, then what else it has.
    async fn is(&self, name: &str) -> String {
        let (_, s) = self.known(name).await;
        let columns = s.columns.iter().map(|c| {
            let default = c.default.as_ref().map(|d| format!(" = {d}")).unwrap_or_default();
            let comment = c.comment.as_ref().map(|c| format!(" '{c}'")).unwrap_or_default();
            format!("{} {}{}{default}{comment}", c.name, c.type_name, if c.nullable { "" } else { "!" })
        });
        let indexes = s.indexes.iter().map(|i| format!("[{} {}]", i.name, i.covers.join("+")));
        columns.chain(indexes).collect::<Vec<_>>().join(", ")
    }
}

/// Commits what's staged as the window does: rows, then tables, then what's done to whole ones.
async fn make(session: &Session, changes: &ChangeSet) -> Result<(), Failure> {
    let edits: Vec<_> = changes.statements(D).into_iter().flat_map(|t| t.statements).collect();
    let mut runs = Vec::new();
    for table in changes.schema(D, session.can()) {
        let plan = table.plan.unwrap_or_else(|why| panic!("{why}"));
        assert!(!plan.rebuild);
        runs.push(SchemaRun::of(plan.statements().cloned().collect()));
    }
    for staged in changes.actions() {
        runs.push(SchemaRun::of(staged.action.statements(D, &staged.table)));
    }
    write::commit(session, &edits, &runs).await.map_err(|f| *f.failure)
}

/// What's said to stop it before Commit.
fn stopped(changes: &ChangeSet, session: &Session) -> Vec<String> {
    let all = changes.schema(D, session.can());
    all.into_iter().flat_map(|t| t.troubles).filter(|t| t.block).map(|t| t.text).collect()
}

fn added(a: &mut Alter, name: &str, type_name: &str, nullable: bool, default: Option<&str>) -> u64 {
    let id = a.next_id();
    a.added.push(NewColumn {
        id,
        name: name.into(),
        type_name: type_name.into(),
        nullable,
        default: default.map(str::to_owned),
        comment: None,
    });
    id
}

fn index(a: &mut Alter, columns: Vec<ColumnRef>, unique: bool) {
    let id = a.next_id();
    a.new_indexes.push(NewIndex {
        id,
        name: String::new(),
        columns,
        descending: BTreeSet::new(),
        unique,
        method: None,
        condition: None,
        replaces: None,
        key: false,
        drops_first: Vec::new(),
    });
}

fn old(name: &str) -> ColumnRef {
    ColumnRef::Existing(name.into())
}

fn delete(sequences: Vec<TableRef>) -> TableAction {
    TableAction::Delete { cascade: false, views: Vec::new(), keys: Vec::new(), sequences }
}

const EMPTY: TableAction = TableAction::Truncate { also: Vec::new(), restart: false };

// ---- What it does -------------------------------------------------------------------------

/// Every kind of change there is, one commit after another, the file whole after each.
#[tokio::test]
async fn every_change_to_a_table_is_made_and_lasts() {
    let file = Open::of(
        "f.duckdb",
        &format!(
            "{SHOP} CREATE TABLE t (a INTEGER, b VARCHAR DEFAULT 'x', c DOUBLE);
        INSERT INTO t SELECT i, 'row ' || i, i / 2 FROM range(3000) r(i)"
        ),
    )
    .await;
    assert_eq!(file.is("t").await, "a INTEGER, b VARCHAR = 'x', c DOUBLE");
    type Step = (&'static str, Box<dyn FnOnce(&mut Alter)>, &'static str);
    let steps: Vec<Step> = vec![
        (
            "columns added",
            Box::new(|a| {
                added(a, "d", "DATE", true, None);
                added(a, "e", "INTEGER", false, Some("7"));
                let id = added(a, "f g", "VARCHAR(20)", true, Some("'it''s'"));
                a.added.iter_mut().find(|c| c.id == id).unwrap().comment = Some("said 'so'".into());
            }),
            "a INTEGER, b VARCHAR = 'x', c DOUBLE, d DATE, e INTEGER! = 7, f g VARCHAR = 'it''s' 'said 'so''",
        ),
        (
            "renamed, two at once and one to a word that needs quotes",
            Box::new(|a| {
                a.renamed.insert("a".into(), "id".into());
                a.renamed.insert("f g".into(), "select".into());
            }),
            "id INTEGER, b VARCHAR = 'x', c DOUBLE, d DATE, e INTEGER! = 7, select VARCHAR = 'it''s' 'said 'so''",
        ),
        (
            "a new type, and a new name with it",
            Box::new(|a| {
                a.retyped.insert("c".into(), "DECIMAL(12,2)".into());
                a.renamed.insert("c".into(), "price".into());
                a.retyped.insert("id".into(), "BIGINT".into());
            }),
            "id BIGINT, b VARCHAR = 'x', price DECIMAL(12,2), d DATE, e INTEGER! = 7, select VARCHAR = 'it''s' \
             'said 'so''",
        ),
        (
            "NULL and defaults, on and off",
            Box::new(|a| {
                a.nullable.insert("id".into(), false);
                a.nullable.insert("e".into(), true);
                a.defaults.insert("b".into(), None);
                a.defaults.insert("price".into(), Some("9.5".into()));
                a.comments.insert("id".into(), Some("its number".into()));
                a.comments.insert("select".into(), None);
            }),
            "id BIGINT! 'its number', b VARCHAR, price DECIMAL(12,2) = 9.5, d DATE, e INTEGER = 7, select VARCHAR \
             = 'it''s'",
        ),
        (
            "dropped, with others changed beside them",
            Box::new(|a| {
                a.dropped.insert("e".into());
                a.dropped.insert("select".into());
                a.renamed.insert("d".into(), "e".into());
                added(a, "select", "BOOLEAN", true, Some("true"));
            }),
            "id BIGINT! 'its number', b VARCHAR, price DECIMAL(12,2) = 9.5, e DATE, select BOOLEAN = true",
        ),
        (
            "indexes, on a column that's new too",
            Box::new(|a| {
                let new = added(a, "n", "INTEGER", true, None);
                index(a, vec![old("id")], true);
                index(a, vec![old("b"), ColumnRef::Added(new)], false);
            }),
            "id BIGINT! 'its number', b VARCHAR, price DECIMAL(12,2) = 9.5, e DATE, select BOOLEAN = true, n \
             INTEGER, [t_b_n_idx b+n], [t_id_key id]",
        ),
        (
            "what it takes while an index is on it",
            Box::new(|a| {
                added(a, "late", "VARCHAR", true, Some("'yes'"));
                a.defaults.insert("n".into(), Some("3".into()));
                a.comments.insert("n".into(), Some("counted".into()));
            }),
            "id BIGINT! 'its number', b VARCHAR, price DECIMAL(12,2) = 9.5, e DATE, select BOOLEAN = true, n \
             INTEGER = 3 'counted', late VARCHAR = 'yes', [t_b_n_idx b+n], [t_id_key id]",
        ),
        (
            "indexes dropped, one built in place of another",
            Box::new(|a| {
                a.dropped_indexes.insert("t_b_n_idx".into());
                a.dropped_indexes.insert("t_id_key".into());
                index(a, vec![old("id")], false);
            }),
            "id BIGINT! 'its number', b VARCHAR, price DECIMAL(12,2) = 9.5, e DATE, select BOOLEAN = true, n \
             INTEGER = 3 'counted', late VARCHAR = 'yes', [t_id_idx id]",
        ),
        (
            "the last one dropped",
            Box::new(|a| {
                a.dropped_indexes.insert("t_id_idx".into());
            }),
            "id BIGINT! 'its number', b VARCHAR, price DECIMAL(12,2) = 9.5, e DATE, select BOOLEAN = true, n \
             INTEGER = 3 'counted', late VARCHAR = 'yes'",
        ),
    ];
    for (what, edit, after) in steps {
        file.alter("t", edit).await;
        assert_eq!(file.is("t").await, after, "{what}");
        let id = if what == "columns added" { "a" } else { "id" };
        let rows = file.one(&format!("SELECT count(*) || ' ' || sum({id}) FROM t"));
        assert_eq!(rows, "3000 4498500", "{what}");
    }
    let all = "SELECT string_agg(DISTINCT late || ' ' || price, ',') FILTER (WHERE id = 5) FROM t";
    assert_eq!(file.one(all), "yes 2.50");
    file.act("t", TableAction::Rename { to: "T two".into(), views: Vec::new() }).await.unwrap();
    file.act("T two", EMPTY).await.unwrap();
    assert_eq!(file.one("SELECT count(*) FROM \"T two\""), "0");
    file.act("T two", delete(Vec::new())).await.unwrap();
    assert_eq!(file.after("SELECT string_agg(table_name, ',') FROM duckdb_tables()").await, "plans");
}

/// Rows and their table in one commit: the rows first, under the old names, and neither
/// without the other.
#[tokio::test]
async fn rows_and_their_table_change_in_one_commit_or_not_at_all() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n VARCHAR, gone VARCHAR);
        INSERT INTO t VALUES (1, '10', 'a'), (2, 'many', 'b'), (3, '30', 'c')",
    )
    .await;
    let (info, shape) = file.table("main", "t").await;
    let key = |id: &str| vec![KeyPart::Text(id.into())];
    for fits in [false, true] {
        let mut changes = file
            .staged("t", |a| {
                a.retyped.insert("n".into(), "INTEGER".into());
                a.renamed.insert("n".into(), "seats".into());
                a.dropped.insert("gone".into());
            })
            .await;
        let to = if fits { "20" } else { "lots" };
        changes.stage(&info, &shape, key("2"), 1, Some("many".into()), Some(to.into()));
        changes.delete_row(&info, &shape, key("3"), vec![]);
        let before = file.sound();
        let made = make(&file.session, &changes).await;
        assert_eq!(made.is_ok(), fits, "{made:?}");
        if let Err(said) = made {
            assert!(said.message.contains("Could not convert string 'lots'"), "{said:?}");
            let hint = said.hint.unwrap();
            assert!(hint.contains("While running ALTER TABLE") && hint.contains("still staged"), "{hint}");
            assert_eq!(file.sound(), before);
        }
    }
    assert_eq!(
        file.is("t").await,
        "id INTEGER!, seats INTEGER, [PRIMARY id]".replace("PRIMARY", &pk(&file).await)
    );
    assert_eq!(
        file.after("SELECT string_agg(id || ' ' || seats, ',' ORDER BY id) FROM t").await,
        "1 10,2 20"
    );
}

async fn pk(file: &Open) -> String {
    file.known("t").await.1.indexes[0].name.clone()
}

/// A new table with all that one can have, in a schema whose names need quotes: it's numbered
/// by itself, its keys and checks hold, and it goes with its sequence or without.
#[tokio::test]
async fn a_new_table_has_all_it_was_given() {
    let file = Open::of(
        "f.duckdb",
        "CREATE SCHEMA \"it's\";
        CREATE TABLE \"it's\".plans (id BIGINT PRIMARY KEY, name VARCHAR UNIQUE);
        INSERT INTO \"it's\".plans VALUES (1, 'a'), (2, 'b')",
    )
    .await;
    let (plans, _) = file.known("it's.plans").await;
    let key = TableRef { schema: Some("it's".into()), name: "new".into(), is_view: false };
    let made = |name: &'static str| {
        let (plans, key) = (plans.clone(), key.clone());
        let mut changes = ChangeSet::default();
        changes.start_table(&key, Arc::new(Structure { server: "DuckDB", ..Default::default() }), |a| {
            let id = added(a, "Id", "BIGINT", false, None);
            a.create = Some(NewTable {
                name: name.into(),
                primary: vec![id],
                numbered: Some(id),
                ..NewTable::default()
            });
            let plan = added(a, "plan", "BIGINT", true, None);
            let price = added(a, "price", "DECIMAL(10,2)", false, Some("1.5"));
            a.added.last_mut().unwrap().comment = Some("each".into());
            let mail = added(a, "e-mail", "VARCHAR", true, None);
            index(a, vec![ColumnRef::Added(mail)], true);
            index(a, vec![ColumnRef::Added(plan), ColumnRef::Added(price)], false);
            let id = a.next_id();
            a.new_keys.push(NewKey {
                id,
                name: "named".into(),
                columns: vec![ColumnRef::Added(plan)],
                target: plans.table.clone(),
                target_label: plans.label.clone(),
                target_columns: vec!["id".into()],
                target_types: vec!["BIGINT".into()],
                on_update: "NO ACTION".into(),
                on_delete: "NO ACTION".into(),
                replaces: None,
            });
            let id = a.next_id();
            let expression = "price > 0 AND plan IS NOT NULL".into();
            a.new_checks.push(NewCheck { id, name: "named too".into(), expression, replaces: None });
        });
        changes
    };
    let changes = made("a \"b\" c");
    assert_eq!(stopped(&changes, &file.session), Vec::<String>::new());
    make(&file.session, &changes).await.unwrap();
    file.sound();
    let t = r#""it's"."a ""b"" c""#;
    let put = |values: &str| format!("INSERT INTO {t} (plan, \"e-mail\") VALUES {values}");
    let mut file = file;
    file.run(&put("(1, 'x'), (2, 'y')")).await.unwrap();
    for (bad, why) in [("(9, 'z')", "foreign key"), ("(NULL, 'z')", "CHECK"), ("(1, 'x')", "Duplicate")] {
        let refused = file.run(&put(bad)).await.unwrap_err();
        assert!(refused.failure.message.contains(why), "{bad}: {refused:?}");
    }
    let rows = format!("SELECT string_agg(\"Id\" || ' ' || price, ',' ORDER BY \"Id\") FROM {t}");
    assert_eq!(file.one(&rows), "1 1.50,2 1.50");
    let (info, s) = file.known("it's.a \"b\" c").await;
    assert_eq!((s.foreign_keys.len(), s.checks.len()), (1, 1), "{s:?}");
    let sequences = alter::duckdb::own_sequences(&info.table, &s);
    assert_eq!(sequences.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["a \"b\" c_Id_seq"]);

    // Without its sequence: one made again under its name carries on from there.
    file.act("it's.a \"b\" c", delete(Vec::new())).await.unwrap();
    make(&file.session, &made("a \"b\" c")).await.unwrap();
    file.run(&put("(1, 'x')")).await.unwrap();
    let next: i64 = file.one(&format!("SELECT \"Id\" FROM {t}")).parse().unwrap();
    assert!(next > 2, "{next}");
    // With it, nothing's left, and one made again starts at 1.
    file.act("it's.a \"b\" c", delete(sequences)).await.unwrap();
    assert_eq!(file.one("SELECT count(*) FROM duckdb_sequences()"), "0");
    make(&file.session, &made("a \"b\" c")).await.unwrap();
    file.run(&put("(1, 'x')")).await.unwrap();
    assert_eq!(file.after(&format!("SELECT \"Id\" FROM {t}")).await, "1");
}

/// A schema, or `main`, named as the file is, where every name with a schema could be either's.
#[tokio::test]
async fn a_file_named_as_its_schema_is_no_different() {
    for (name, schema) in [("main.duckdb", "main"), ("shop.duckdb", "shop"), ("temp.duckdb", "main")] {
        let within = if schema == "main" { "" } else { "shop.shop." };
        let make_schema = if schema == "main" { "" } else { "CREATE SCHEMA shop;" };
        let sql =
            format!("{make_schema} CREATE TABLE {within}t (a INTEGER); INSERT INTO {within}t VALUES (1)");
        let file = Open::of(name, &sql).await;
        let t = format!("{schema}.t");
        file.alter(&t, |a| {
            a.renamed.insert("a".into(), "b".into());
            index(a, vec![old("a")], false);
        })
        .await;
        file.alter(&t, |a| {
            a.dropped_indexes.insert("t_b_idx".into());
        })
        .await;
        let mut changes = ChangeSet::default();
        let key = TableRef { schema: Some(schema.into()), name: "new".into(), is_view: false };
        changes.start_table(&key, Arc::new(Structure { server: "DuckDB", ..Default::default() }), |a| {
            let id = added(a, "id", "BIGINT", false, None);
            added(a, "n", "INTEGER", true, None);
            a.create = Some(NewTable {
                name: "made".into(),
                primary: vec![id],
                numbered: Some(id),
                ..NewTable::default()
            });
        });
        make(&file.session, &changes).await.unwrap_or_else(|f| panic!("{name}: {f:?}"));
        file.sound();
        let mut file = file;
        let full = format!("{within}made");
        file.run(&format!("INSERT INTO {full} (n) VALUES (7)")).await.unwrap();
        let (info, s) = file.known(&format!("{schema}.made")).await;
        let sequences = alter::duckdb::own_sequences(&info.table, &s);
        assert_eq!(sequences.len(), 1, "{name}: {:?}", s.columns);
        assert_eq!(file.one(&format!("SELECT id FROM {full}")), "1", "{name}");
        file.act(&t, TableAction::Rename { to: "u".into(), views: Vec::new() }).await.unwrap();
        file.act(&format!("{schema}.u"), EMPTY).await.unwrap();
        file.act(&format!("{schema}.made"), delete(sequences)).await.unwrap();
        let left = "SELECT (SELECT string_agg(table_name, ',') FROM duckdb_tables()) || (SELECT count(*) FROM duckdb_sequences())";
        assert_eq!(file.after(left).await, "u0", "{name}");
    }
}

/// A table and the one it points at, both deleted in one commit, the pointing one first.
#[tokio::test]
async fn a_table_and_what_it_points_at_go_together() {
    let file = Open::of(
        "f.duckdb",
        &format!(
            "{SHOP} CREATE TABLE kid (plan INTEGER REFERENCES plans (id));
        INSERT INTO kid VALUES (1); CREATE VIEW \"both\" AS SELECT * FROM plans JOIN kid ON plan = id"
        ),
    )
    .await;
    let refused = file.act("plans", delete(Vec::new())).await.unwrap_err();
    assert_eq!(refused.message, "Another table's foreign key points at this one", "{refused:?}");
    let refused = file.act("plans", EMPTY).await.unwrap_err();
    assert_eq!(refused.message, "Rows in another table point at this one's", "{refused:?}");
    file.sound();
    let mut changes = ChangeSet::default();
    changes.stage_action(&file.known("kid").await.0, delete(Vec::new()));
    let view = TableRef { schema: Some("main".into()), name: "both".into(), is_view: true };
    let action = TableAction::Delete { cascade: false, views: vec![view], keys: vec![], sequences: vec![] };
    changes.stage_action(&file.known("plans").await.0, action);
    make(&file.session, &changes).await.unwrap();
    assert_eq!(file.sound(), Vec::<String>::new());
}

// ---- What it won't do ---------------------------------------------------------------------

type Edit = fn(&mut Alter);

fn renames(a: &mut Alter) {
    a.renamed.insert("b".into(), "z".into());
}
fn retypes(a: &mut Alter) {
    a.retyped.insert("b".into(), "BIGINT".into());
}
fn strict(a: &mut Alter) {
    a.nullable.insert("b".into(), false);
}
fn drops(a: &mut Alter) {
    a.dropped.insert("b".into());
}
fn adds_strict(a: &mut Alter) {
    added(a, "n", "INTEGER", false, Some("1"));
}

/// Each thing the app says DuckDB won't do, DuckDB won't. When one of these fails after an
/// upgrade, DuckDB has learnt to, and the app can stop saying it.
#[tokio::test]
async fn what_s_said_to_be_impossible_still_is() {
    let table = "CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER);";
    let rows = "INSERT INTO t VALUES (1, 1, 1), (2, 2, 2);";
    let held: [Edit; 5] = [renames, retypes, strict, drops, adds_strict];
    let mut cases: Vec<(String, Edit, &str)> = Vec::new();
    for edit in held {
        cases.push((format!("{table} {rows} CREATE INDEX t_c ON t (c);"), edit, "has the index t_c"));
        let pointed = "CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER, c INTEGER); CREATE TABLE kid (a INTEGER \
                       REFERENCES t (a));";
        cases.push((format!("{pointed} {rows}"), edit, "and kid has a foreign key to it"));
        let trigger = "CREATE TABLE log (n INTEGER); CREATE TRIGGER watch AFTER INSERT ON t FOR EACH STATEMENT \
                       INSERT INTO log SELECT count(*) FROM t;";
        cases.push((format!("{table} {rows} {trigger}"), edit, "has the trigger watch"));
    }
    let keyed = |b: &str| format!("CREATE TABLE t (a INTEGER, b INTEGER {b}, c INTEGER);");
    let pointing = "CREATE TABLE p (id INTEGER PRIMARY KEY); INSERT INTO p VALUES (1), (2);";
    let to = format!("{pointing} CREATE TABLE t (a INTEGER, b INTEGER REFERENCES p (id), c INTEGER);");
    for (sql, edit, says) in [
        (keyed("PRIMARY KEY"), drops as Edit, "b is in the primary key, which DuckDB can't drop"),
        (keyed("UNIQUE"), drops, "b is in a unique key, which DuckDB can't drop"),
        (to.clone(), drops, "b is in a foreign key, which DuckDB can't drop"),
        (keyed("CHECK (b <= c)"), drops, "b is in a check with another column"),
        (
            "CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER PRIMARY KEY);".into(),
            drops,
            "b is before c, which is in the primary key",
        ),
        (keyed("PRIMARY KEY"), retypes, "b is in the primary key, and DuckDB can't change the type"),
        (keyed("UNIQUE"), retypes, "b is in a unique key, and DuckDB can't change the type"),
        (keyed("CHECK (b > 0)"), retypes, "b is in a check, and DuckDB can't change the type"),
        (to.clone(), retypes, "b is in a foreign key, and DuckDB can't change the type"),
        (to.clone(), renames, "b is in a foreign key, and DuckDB can't rename"),
        (
            "CREATE TABLE t (a INTEGER, b INTEGER AS (a + 1), c INTEGER);".into(),
            retypes,
            "DuckDB works b out itself",
        ),
        (
            "CREATE TABLE t (a INTEGER, b INTEGER AS (a + 1), c INTEGER);".into(),
            strict,
            "DuckDB works b out itself",
        ),
    ] {
        let rows = if sql.contains("AS (a") { "INSERT INTO t (a, c) VALUES (1, 1);" } else { rows };
        cases.push((format!("{sql} {rows}"), edit, says));
    }
    for (n, (sql, edit, says)) in cases.iter().enumerate() {
        let file = Open::of(&format!("f{n}.duckdb"), sql).await;
        let changes = file.staged("t", edit).await;
        let said = stopped(&changes, &file.session);
        assert!(said.iter().any(|t| t.contains(says)), "{sql}: {says} isn't in {said:?}");
        let before = file.sound();
        let refused = make(&file.session, &changes).await;
        assert!(refused.is_err(), "DuckDB does it now: {sql} {said:?}");
        assert_eq!(file.sound(), before, "{sql}");
    }
}

/// What DuckDB lets a held table, or a column in a key, do: none of it is stopped.
#[tokio::test]
async fn what_can_be_done_isn_t_stopped() {
    let table = "CREATE TABLE p (id INTEGER PRIMARY KEY); INSERT INTO p VALUES (1);
        CREATE TABLE t (a INTEGER UNIQUE CHECK (a > 0), b INTEGER, c INTEGER CHECK (c > 0), d INTEGER AS (a + 1),
                        p INTEGER REFERENCES p (id));
        INSERT INTO t (a, b, c, p) VALUES (1, 1, 1, 1);";
    let edits: [(&str, Edit); 7] = [
        ("a key's column renamed, a check's too", |a| {
            a.renamed.insert("a".into(), "x".into());
            a.renamed.insert("c".into(), "y".into());
        }),
        ("a key's column made NOT NULL", |a| {
            a.nullable.insert("a".into(), false);
        }),
        ("a foreign key's column too", |a| {
            a.nullable.insert("p".into(), false);
        }),
        ("one worked out renamed", |a| {
            a.renamed.insert("d".into(), "x".into());
        }),
        ("a type changed", |a| {
            a.retyped.insert("b".into(), "VARCHAR".into());
        }),
        ("a default for a key's column", |a| {
            a.defaults.insert("p".into(), Some("1".into()));
        }),
        ("a NOT NULL column added", adds_strict),
    ];
    for (n, (what, edit)) in edits.into_iter().enumerate() {
        println!("{what}");
        Open::of(&format!("f{n}.duckdb"), table).await.alter("t", edit).await;
    }
    // A check on one column alone goes with it, and so does one worked out.
    let file = Open::of(
        "last.duckdb",
        "CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER CHECK (b > 0), c INTEGER AS (a + 1))",
    )
    .await;
    file.alter("t", drops).await;
    file.alter("t", |a| {
        a.dropped.insert("c".into());
    })
    .await;
    assert!(file.is("t").await.starts_with("a INTEGER!, ["), "{}", file.is("t").await);
}

/// A rename of a table that DuckDB can't do, or does and is broken by.
#[tokio::test]
async fn a_table_that_can_t_be_renamed_says_why() {
    let index = |a: &mut Alter| index(a, vec![old("b")], false);
    let gone = |a: &mut Alter| {
        a.dropped_indexes.insert("t_b".into());
    };
    let t = "CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER);";
    let cases: [(String, Option<Edit>, &str); 8] = [
        (format!("{t} CREATE INDEX t_b ON t (b);"), None, "while it has the index t_b. Drop it first"),
        (format!("{t} CREATE TABLE kid (a INTEGER REFERENCES t (a));"), None, "kid has a key pointing at it"),
        (
            format!("{SHOP} CREATE TABLE t (b INTEGER REFERENCES plans (id));"),
            None,
            "t has a foreign key to plans",
        ),
        (
            "CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER REFERENCES t (a));".into(),
            None,
            "t has a foreign key to t",
        ),
        (t.into(), Some(index), "in the same commit as the change staged to its new index"),
        (format!("{t} CREATE INDEX t_b ON t (b);"), Some(gone), "the change staged to the index t_b"),
        (
            format!(
                "{t} CREATE TABLE log (n INTEGER); CREATE TRIGGER w AFTER INSERT ON t FOR EACH ROW INSERT INTO \
                     log VALUES (NEW.a);"
            ),
            None,
            "while it has the trigger w",
        ),
        (t.into(), None, ""),
    ];
    for (n, (sql, edit, says)) in cases.into_iter().enumerate() {
        let file = Open::of(&format!("f{n}.duckdb"), &sql).await;
        let mut changes = match edit {
            Some(edit) => file.staged("t", edit).await,
            None => ChangeSet::default(),
        };
        let (info, s) = file.known("t").await;
        let said = alter::duckdb::rename_stopped(changes.alter(&info.table), &info.table, "t", &s);
        assert!(said.as_deref().unwrap_or_default().contains(says), "{sql}: {said:?}");
        assert_eq!(said.is_none(), says.is_empty(), "{sql}: {said:?}");
        changes.stage_action(&info, TableAction::Rename { to: "u".into(), views: Vec::new() });
        let before = file.sound();
        let done = make(&file.session, &changes).await;
        assert_eq!(done.is_ok(), says.is_empty(), "{sql}: {done:?}");
        if done.is_err() {
            assert_eq!(file.sound(), before, "{sql}");
        }
        if edit.is_some() {
            // Said of the change, too, where the rename was staged first.
            let said = stopped(&changes, &file.session);
            assert!(said.iter().any(|t| t.contains("can't rename the table in the same commit")), "{said:?}");
        }
    }
}

// ---- What it takes to its harm --------------------------------------------------------------

/// The three things DuckDB does in one commit that cost it the file or its engine: the driver
/// refuses each by itself, with no check in front, and what's near them it lets through.
#[tokio::test]
async fn what_would_break_the_file_never_runs() {
    let shop = "CREATE TABLE p (id INTEGER PRIMARY KEY); INSERT INTO p VALUES (1);
        CREATE TABLE \"T a\" (id INTEGER, b INTEGER, c INTEGER); INSERT INTO \"T a\" VALUES (1, 1, 1), (2, 2, 2);
        CREATE INDEX \"I b\" ON \"T a\" (b);
        CREATE TABLE free (id INTEGER, b INTEGER); INSERT INTO free VALUES (1, 1);
        CREATE TABLE kid (id INTEGER, p INTEGER REFERENCES p (id));
        CREATE TABLE log (n INTEGER); CREATE TABLE watched (id INTEGER); INSERT INTO watched VALUES (1);
        CREATE TRIGGER w AFTER INSERT ON watched FOR EACH ROW INSERT INTO log VALUES (NEW.id)";
    let gone = r#"DROP INDEX "main"."I b""#;
    let refused: [(&str, &[&str], &[&str]); 10] = [
        ("drop an index", &[], &[gone, r#"ALTER TABLE "main"."T a" RENAME COLUMN "b" TO "z""#]),
        ("drop an index", &[], &[gone, r#"ALTER TABLE "main"."T a" RENAME TO "u""#]),
        ("drop an index", &[], &[r#"ALTER TABLE "t A" DROP COLUMN c"#, r#"DROP INDEX "i B""#]),
        ("drop an index", &[], &[gone, r#"ALTER TABLE "T a" ALTER COLUMN c TYPE BIGINT"#]),
        ("drop an index", &[], &[gone, r#"ALTER TABLE "T a" ADD COLUMN n INTEGER DEFAULT 1 NOT NULL"#]),
        ("build a table's indexes", &["UPDATE free SET b = 9 WHERE id = 1"], &["CREATE INDEX f ON free (b)"]),
        (
            "build a table's indexes",
            &["DELETE FROM free WHERE id = 1"],
            &["CREATE UNIQUE INDEX f ON \"main\".\"FREE\" (b)"],
        ),
        (
            "build a table's indexes",
            &["INSERT INTO \"main\".\"free\" (id) VALUES (5)"],
            &["ALTER TABLE free ADD COLUMN n INTEGER", "ALTER TABLE free ALTER COLUMN id SET NOT NULL"],
        ),
        ("rename a table that has a foreign key", &[], &[r#"ALTER TABLE "main"."KID" RENAME TO "u""#]),
        (
            "rename a table that has a foreign key",
            &["UPDATE free SET b = 9 WHERE id = 1"],
            &["ALTER TABLE kid RENAME TO u"],
        ),
    ];
    let file = Open::of("f.duckdb", shop).await;
    let before = file.sound();
    let commit = async |edits: &[&str], schema: &[&str]| {
        let edits: Vec<_> =
            edits.iter().map(|sql| write::Statement::alone((*sql).into(), vec![], (*sql).into())).collect();
        let run = SchemaRun::of(schema.iter().map(|s| (*s).to_owned()).collect());
        write::commit(&file.session, &edits, &[run]).await.map_err(|f| f.failure)
    };
    for (what, edits, schema) in refused {
        let said = commit(edits, schema).await.unwrap_err();
        assert!(said.message.contains("DuckDB can't") && said.message.contains(what), "{schema:?}: {said:?}");
        assert!(said.hint.as_deref().is_some_and(|h| h.contains("still staged")), "{said:?}");
        assert_eq!(file.sound(), before, "{schema:?}");
    }
    let taken: [(&[&str], &[&str]); 7] = [
        (
            &["UPDATE watched SET id = 3 WHERE id = 1"],
            &[
                "DROP TRIGGER w ON watched",
                "ALTER TABLE watched RENAME TO seen",
                "ALTER TABLE log RENAME COLUMN n TO m",
            ],
        ),
        (&["UPDATE free SET b = 9 WHERE id = 1"], &[r#"CREATE INDEX c ON "T a" (c)"#]),
        (&[r#"UPDATE "T a" SET c = 9 WHERE id = 1"#], &["CREATE INDEX f ON free (b)"]),
        (&[], &[gone, r#"DROP INDEX c"#, r#"ALTER TABLE "T a" ADD COLUMN "NOT NULL" INTEGER DEFAULT 3"#]),
        (&["UPDATE free SET b = 8 WHERE id = 1"], &["DROP INDEX f"]),
        (&["UPDATE free SET b = 7 WHERE id = 1"], &["ALTER TABLE free RENAME COLUMN b TO \"RENAME TO\""]),
        (&[], &["ALTER TABLE kid ADD COLUMN n INTEGER", "ALTER TABLE \"T a\" RENAME TO \"kid 2\""]),
    ];
    for (edits, schema) in taken {
        commit(edits, schema).await.unwrap_or_else(|f| panic!("{schema:?}: {f:?}"));
        file.sound();
    }
    // The tab still works: no engine was lost to any of it.
    let mut file = file;
    assert_eq!(file.run("SELECT count(*) FROM \"kid 2\"").await.unwrap(), [[Some("2".to_owned())]]);
}

/// A type is typed by hand and goes into the statement as it is. More than one statement is
/// never run, so nothing gets in behind one, past what's checked or into what only reads.
#[tokio::test]
async fn a_type_with_more_in_it_runs_nothing() {
    let file = Open::of("f.duckdb", SHOP).await;
    let before = file.sound();
    let (info, _) = file.known("plans").await;
    for (typed, says) in [
        ("BIGINT; DROP TABLE plans", "Only one statement can run at a time"),
        ("BIGINT); DROP TABLE plans; SELECT (1", "syntax error"),
    ] {
        let probe = Probe::Type { column: "seats".into(), from: "INTEGER".into(), to: typed.into() };
        let found = alter::probe(&file.session, &info.table, &probe, "plans").await;
        assert_eq!(found.level, Level::Block, "{typed}: {found:?}");
        let changes = file.staged("plans", |a| drop(a.retyped.insert("seats".into(), typed.into()))).await;
        let said = make(&file.session, &changes).await.unwrap_err();
        assert!(said.message.contains(says), "{typed}: {said:?}");
        assert_eq!(file.sound(), before, "{typed}");
    }
}

/// The same three, asked of the app: said where they're staged.
#[tokio::test]
async fn what_would_break_the_file_is_said_before_commit() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, b INTEGER, c INTEGER);
        INSERT INTO t VALUES (1, 1, 1), (2, 2, 2); CREATE INDEX t_b ON t (b); CREATE INDEX t_c ON t (c)",
    )
    .await;
    let gone = |a: &mut Alter| {
        a.dropped_indexes.insert("t_b".into());
        a.dropped_indexes.insert("t_c".into());
        renames(a);
        added(a, "n", "INTEGER", false, Some("1"));
    };
    let said = stopped(&file.staged("t", gone).await, &file.session);
    assert_eq!(
        said,
        [
            "DuckDB can't safely drop the index t_b and the index t_c and rename a column or add a NOT NULL column in one \
          commit. Commit the drop on its own first."
        ]
    );
    // One commit, then the other.
    file.alter("t", |a| {
        a.dropped_indexes.insert("t_b".into());
        a.dropped_indexes.insert("t_c".into());
    })
    .await;
    file.alter("t", renames).await;

    let (info, shape) = file.table("main", "t").await;
    let edits: [(&str, Edit); 2] = [
        ("build an index", |a| index(a, vec![old("z")], false)),
        ("make a column NOT NULL", |a| {
            a.nullable.insert("z".into(), false);
        }),
    ];
    for (what, edit) in edits {
        for rows in 0..3 {
            let mut changes = file.staged("t", edit).await;
            assert_eq!(stopped(&changes, &file.session), Vec::<String>::new());
            let key = vec![KeyPart::Text("1".into())];
            match rows {
                0 => changes.stage(&info, &shape, key, 2, Some("1".into()), Some("5".into())),
                1 => {
                    changes.delete_row(&info, &shape, key, vec![]);
                }
                _ => {
                    let cells =
                        vec![NewCell::Set(Some("8".into())), NewCell::Set(Some("8".into())), NewCell::Unset];
                    changes.add_row(&info, &shape, cells, vec![false; 3]);
                }
            }
            let said = stopped(&changes, &file.session);
            assert!(
                said.len() == 1 && said[0].contains(&format!("can't {what} in the same commit")),
                "{said:?}"
            );
        }
    }
    file.alter("t", edits[1].1).await;
    file.alter("t", edits[0].1).await;
}

// ---- What's asked first ---------------------------------------------------------------------

/// A new type is tried on the values there are, read-only: what wouldn't fit stops it, what
/// would read otherwise is said, and a number that's the same number isn't.
#[tokio::test]
async fn a_new_type_is_tried_on_the_values_first() {
    let file = Open::of("f.duckdb", "CREATE TABLE t (words VARCHAR DEFAULT 'none', digits VARCHAR DEFAULT '7',
            zeros VARCHAR, whole BIGINT, big BIGINT, price DECIMAL(10,3), tenth FLOAT, half DOUBLE, day VARCHAR,
            maybe BOOLEAN, empty VARCHAR, listed INTEGER[]);
        INSERT INTO t VALUES ('one', '1', '007', 1, 9007199254740993, 1.250, 0.1, 0.5, '2026-01-02', true, NULL, [1]),
                             ('two', '2', '7', 2, 1, 2.125, 2, 1e300, '2026-01-03', false, NULL, [2]),
                             (NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)").await;
    let (info, s) = file.known("t").await;
    let before = file.sound();
    for (column, to, level, says) in [
        ("words", "INTEGER", Level::Block, "Could not convert string"),
        ("digits", "INTEGER", Level::Ok, ""),
        ("zeros", "INTEGER", Level::Warn, "007 → 7"),
        ("whole", "INTEGER", Level::Ok, ""),
        ("whole", "DOUBLE", Level::Ok, ""),
        ("big", "INTEGER", Level::Block, "out of range"),
        ("big", "DOUBLE", Level::Warn, "9007199254740993 → 9007199254740992.0"),
        ("price", "DECIMAL(12,3)", Level::Ok, ""),
        ("price", "DECIMAL(10,2)", Level::Warn, "2.125 → 2.13"),
        ("price", "DECIMAL(4,3)", Level::Ok, ""),
        ("tenth", "DOUBLE", Level::Warn, ""),
        ("tenth", "INTEGER", Level::Warn, "0.1 → 0"),
        ("half", "DECIMAL(10,2)", Level::Block, ""),
        ("half", "VARCHAR", Level::Ok, ""),
        ("day", "DATE", Level::Ok, ""),
        ("maybe", "INTEGER", Level::Warn, "false → 0"),
        ("empty", "UUID", Level::Ok, ""),
        ("listed", "VARCHAR", Level::Ok, ""),
        ("listed", "BIGINT[]", Level::Ok, ""),
        ("words", "BLOB", Level::Ok, ""),
    ] {
        let mut a = Alter::default();
        a.retyped.insert(column.into(), to.into());
        let probes = alter::probes(&a, D, file.session.can(), &s);
        let probe = probes.iter().find(|(p, _)| matches!(p, Probe::Type { .. })).unwrap();
        let found = alter::probe(&file.session, &info.table, &probe.0, "t").await;
        assert_eq!(found.level, level, "{column} to {to}: {found:?}");
        assert!(found.text.contains(says) || found.short.contains(says), "{column} to {to}: {found:?}");
        // As it goes when it's made.
        let changes = file.staged("t", |x| *x = a.clone()).await;
        let conn = engine::open(&file.path, true).unwrap().connect().unwrap();
        conn.raw().execute_batch("BEGIN").unwrap();
        let plan = changes.schema(D, file.session.can()).remove(0).plan.unwrap();
        let done = plan.statements().try_for_each(|sql| conn.raw().execute_batch(sql));
        let _ = conn.raw().execute_batch("ROLLBACK");
        assert_eq!(done.is_ok(), level != Level::Block, "{column} to {to}: {done:?}");
    }
    // Its default stays as it was written, and has to fit too.
    for (column, default, level) in [
        ("words", None, Some(Level::Block)),
        ("digits", None, Some(Level::Ok)),
        ("words", Some("3"), None),
        ("price", None, None),
    ] {
        let mut a = Alter::default();
        a.retyped.insert(column.into(), "INTEGER".into());
        if let Some(default) = default {
            a.defaults.insert(column.into(), Some(default.to_owned()));
        }
        let probes = alter::probes(&a, D, file.session.can(), &s);
        let probe = probes.iter().find(|(p, _)| matches!(p, Probe::Default { .. }));
        let found = match probe {
            Some((probe, _)) => Some(alter::probe(&file.session, &info.table, probe, "t").await),
            None => None,
        };
        assert_eq!(found.as_ref().map(|f| f.level), level, "{column} {default:?}: {found:?}");
    }
    assert_eq!(file.sound(), before, "looked at, and no more");
}

/// NULLs and values there twice are found before a commit that they'd fail.
#[tokio::test]
async fn nulls_and_doubles_are_found_first() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER);
        INSERT INTO t VALUES (1, 1, NULL), (1, 2, 3), (NULL, 3, 4)",
    )
    .await;
    let (info, s) = file.known("t").await;
    let mut a = Alter::default();
    for column in ["a", "b", "c"] {
        a.nullable.insert(column.into(), false);
        index(&mut a, vec![old(column)], true);
    }
    let mut found = Vec::new();
    for (probe, _) in alter::probes(&a, D, file.session.can(), &s) {
        let level = alter::probe(&file.session, &info.table, &probe, "t").await.level;
        found.push(level);
    }
    assert_eq!(
        found.iter().filter(|l| **l == Level::Block).count(),
        3,
        "a and c have NULLs, a has 1 twice: {found:?}"
    );
    assert_eq!(found.iter().filter(|l| **l == Level::Ok).count(), 3, "{found:?}");
}

// ---- What's said when it fails --------------------------------------------------------------

/// Another tab in the middle of a transaction, and values that only deleted rows had.
#[tokio::test]
async fn a_change_that_fails_says_why_plainly() {
    let mut file = Open::of(
        "f.duckdb",
        "CREATE TABLE t (a VARCHAR, b INTEGER);
        INSERT INTO t VALUES ('1', 1), ('x', 2), ('3', 3)",
    )
    .await;
    let builds = |a: &mut Alter| index(a, vec![old("b")], false);
    let adds = |a: &mut Alter| {
        added(a, "n", "INTEGER", true, None);
    };
    for (first, edit, says) in [
        ("UPDATE t SET b = 9 WHERE b = 1", builds as Edit, "aren't committed"),
        (
            "ALTER TABLE t ADD COLUMN z INTEGER",
            adds as Edit,
            "Another tab or window has changed the same table",
        ),
    ] {
        file.run("BEGIN").await.unwrap();
        file.run(first).await.unwrap();
        let said = make(&file.session, &file.staged("t", edit).await).await.unwrap_err();
        assert!(said.message.contains(says), "{first}: {said:?}");
        assert!(
            said.hint
                .as_deref()
                .is_some_and(|h| h.contains("there first") || h.contains("tab that changed them first")),
            "{said:?}"
        );
        file.run("ROLLBACK").await.unwrap();
        file.sound();
    }
    // DuckDB counts what's gone, too.
    file.run("DELETE FROM t WHERE a = 'x'").await.unwrap();
    let changes = file
        .staged("t", |a| {
            a.retyped.insert("a".into(), "INTEGER".into());
        })
        .await;
    if let Err(said) = make(&file.session, &changes).await {
        assert!(said.message.contains("Could not convert string 'x'"), "{said:?}");
        assert!(said.hint.as_deref().is_some_and(|h| h.contains("rows deleted since")), "{said:?}");
    }
    // Held by something the app didn't know of: it came after the structure was read.
    let changes = file.staged("t", renames).await;
    file.run("CREATE INDEX late ON t (b)").await.unwrap();
    let said = make(&file.session, &changes).await.unwrap_err();
    assert!(said.message.contains("Something depends on this table"), "{said:?}");
    file.sound();
}

/// Read-only, it's refused in the transaction, whatever's asked.
#[tokio::test]
async fn the_reading_side_changes_no_table() {
    let file = Open::of("f.duckdb", SHOP).await;
    let before = file.sound();
    let reader = file.session.read_only();
    for sql in [
        "ALTER TABLE plans ADD COLUMN n INTEGER",
        "CREATE INDEX i ON plans (seats)",
        "CREATE SEQUENCE s",
        "TRUNCATE TABLE plans",
        "DROP TABLE plans",
        "COMMENT ON TABLE plans IS 'x'",
    ] {
        let run = SchemaRun::of(vec![sql.into()]);
        let refused =
            reader.as_session().driver().commit(&[], &[run], &write::Watch::default()).await.unwrap_err();
        assert!(refused.failure.message.contains("read-only"), "{sql}: {refused:?}");
    }
    reader.close().await;
    assert_eq!(file.sound(), before);
    assert_eq!(file.after("SELECT count(*) FROM plans").await, "3");
}

/// A trigger holds none of its table's columns, and says what becomes of it: DuckDB leaves it
/// naming what it named, but for the columns whose changes it waits for.
#[tokio::test]
async fn a_trigger_that_names_a_changed_column_is_spoken_of() {
    let sql = "CREATE TABLE t (a INTEGER, b INTEGER, c INTEGER); INSERT INTO t VALUES (1, 1, 1);
        CREATE TABLE log (n INTEGER);
        CREATE TRIGGER v AFTER INSERT ON t FOR EACH ROW INSERT INTO log VALUES (NEW.a);
        CREATE TRIGGER w AFTER UPDATE OF b ON t FOR EACH STATEMENT INSERT INTO log VALUES (1)";
    let file = Open::of("f.duckdb", sql).await;
    let said = async |edit: Edit| {
        let changes = file.staged("t", edit).await;
        let all = changes.schema(D, file.session.can()).remove(0).troubles;
        assert!(all.iter().all(|t| !t.block), "{all:?}");
        all.into_iter().map(|t| t.text).collect::<Vec<_>>()
    };
    let rename_a: Edit = |a| {
        a.renamed.insert("a".into(), "z".into());
    };
    assert_eq!(
        said(rename_a).await,
        ["trigger v uses a by name, and DuckDB doesn't change it: it will fail until changed to use z."]
    );
    assert_eq!(said(renames).await, Vec::<String>::new());
    assert!(said(drops).await[0].starts_with("trigger w uses b. DuckDB drops it anyway"));
    file.alter("t", renames).await;
    file.alter("t", |a| {
        a.dropped_triggers.extend(["v".into(), "w".into()]);
        a.renamed.insert("a".into(), "y".into());
        a.dropped.insert("c".into());
    })
    .await;
    assert_eq!(file.is("t").await, "y INTEGER, z INTEGER");
}
