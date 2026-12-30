//! What a file is said to hold: all of it, whatever it's called, and in SQL that makes it
//! again.

use super::*;
use crate::db::browse::TableRef;
use crate::db::catalog::Catalog as _;
use crate::db::dialect::Dialect;
use crate::db::driver::Driver as _;
use crate::db::duckdb_driver::{self, DuckDriver};
use crate::db::routines::{Kind, Object, Routine};
use crate::db::structure::{IndexKind, Item, Structure};

/// What a file needs before its tables, in SQL as anybody would write it.
const BEFORE_TABLES: &str = r#"
    CREATE SCHEMA app; CREATE SCHEMA "odd, (s)"; CREATE SCHEMA temp;
    CREATE SEQUENCE numbers START 5;
    CREATE SEQUENCE app."odd "" numbers" START 100 INCREMENT 10;
"#;

/// Tables, views, indexes and triggers as awkward as they come, those pointed at first.
const TABLES: &str = r#"
    CREATE TABLE plans(id INTEGER PRIMARY KEY, name VARCHAR UNIQUE);
    CREATE TABLE "people, (all)"(
        id BIGINT PRIMARY KEY DEFAULT nextval('numbers'),
        "Full Name" VARCHAR NOT NULL DEFAULT 'a, (b) "c" ''d'' -- e' CHECK ("Full Name" <> ')'),
        "select" INTEGER CHECK ("select" > 0),
        plan INTEGER REFERENCES plans(id),
        twice BIGINT GENERATED ALWAYS AS (id * 2),
        "a ""q"" b" STRUCT(x INTEGER, "y, z" VARCHAR[]),
        mood ENUM('a,b', 'c)', 'it''s'),
        price DECIMAL(10,2) DEFAULT 1.5,
        tags MAP(VARCHAR, INTEGER),
        either UNION(num INTEGER, str VARCHAR),
        three INTEGER[3],
        seen TIMESTAMPTZ DEFAULT now(),
        data JSON,
        "日本 😀" VARCHAR COLLATE NOCASE,
        UNIQUE ("Full Name", "select"),
        CHECK (id < 100000 OR "Full Name" <> ')'),
        CHECK (length("Full Name") < 50 AND "select" <> 3)
    );
    CREATE TABLE app.orders(
        id INTEGER, line INTEGER, buyer BIGINT DEFAULT nextval('app."odd "" numbers"'), PRIMARY KEY (id, line)
    );
    CREATE TABLE visits(person BIGINT REFERENCES "people, (all)"(id), "at" TIMESTAMP);
    CREATE TABLE app."shipped (""x"")"(
        "order" INTEGER, line INTEGER, note VARCHAR,
        FOREIGN KEY ("order", line) REFERENCES app.orders(id, line)
    );
    CREATE TABLE "odd, (s)"."select"("from" INTEGER, "Where" VARCHAR);
    CREATE TABLE f.temp.kept(a INTEGER);
    CREATE INDEX by_seen ON "people, (all)"(seen, "select");
    CREATE UNIQUE INDEX "odd "" index" ON "people, (all)"((lower("Full Name")), id);
    CREATE INDEX by_from ON "odd, (s)"."select"("from");
    CREATE VIEW names("the, id", "name AS") AS SELECT id, "Full Name" FROM "people, (all)" WHERE "Full Name" <> 'AS';
    CREATE VIEW app."latest (2)" AS SELECT o.id, p."Full Name" FROM app.orders o JOIN "people, (all)" p ON p.id = o.buyer;
    CREATE TRIGGER noted AFTER INSERT ON plans FOR EACH STATEMENT INSERT INTO app.orders(id, line) VALUES (1, 1);
    COMMENT ON TABLE plans IS 'what''s sold; -- all of it';
    COMMENT ON COLUMN plans.name IS 'as printed';
    COMMENT ON VIEW names IS 'just the names';
"#;

/// Those of [`TABLES`], in the order they can be made.
const THEIRS: [(&str, &str, bool); 9] = [
    ("main", "plans", false),
    ("main", "people, (all)", false),
    ("main", "visits", false),
    ("app", "orders", false),
    ("app", "shipped (\"x\")", false),
    ("odd, (s)", "select", false),
    ("temp", "kept", false),
    ("main", "names", true),
    ("app", "latest (2)", true),
];

fn table((schema, name, is_view): (&str, &str, bool)) -> TableRef {
    TableRef { schema: Some(schema.to_owned()), name: name.to_owned(), is_view }
}

async fn made(place: &Place, file: &str, sql: &str) -> DuckDriver {
    let path = place.make(file, sql);
    duckdb_driver::open(&path, true).await.unwrap()
}

// ---- Tables -----------------------------------------------------------------------------------

/// The list has every table and view, the home schema's first, and nothing that's DuckDB's
/// own or somebody's temporary one.
#[tokio::test(flavor = "multi_thread")]
async fn the_list_has_all_of_a_file_s_and_nothing_else() {
    let place = Place::new();
    let driver = made(&place, "f.duckdb", &format!("{BEFORE_TABLES}{TABLES}")).await;
    let mut console = driver.console().await.unwrap();
    console.run("CREATE TEMPORARY TABLE passing(a INTEGER)", None).await.unwrap();
    console.run("CREATE TEMPORARY VIEW glance AS SELECT 1 AS a", None).await.unwrap();
    console.run("INSERT INTO plans VALUES (1, 'x'), (2, 'y')", None).await.unwrap();
    let list = driver.tables().await.unwrap();
    let mut found: Vec<(&str, &str, bool)> = Vec::new();
    for t in &list {
        found.push((t.table.schema.as_deref().unwrap(), &t.table.name, t.table.is_view));
    }
    let homes = found.iter().take_while(|(schema, ..)| *schema == "main").count();
    assert_eq!(homes, 4, "the home schema's come first: {found:?}");
    let label = |name: &str| list.iter().find(|t| t.table.name == name).unwrap().label.clone();
    assert_eq!((label("plans"), label("orders")), ("plans".to_owned(), "app.orders".to_owned()));
    assert_eq!(list.iter().find(|t| t.table.name == "plans").unwrap().estimated_rows, Some(2));
    let mut theirs = THEIRS.to_vec();
    theirs.sort_unstable();
    found.sort_unstable();
    assert_eq!(found, theirs);
}

/// A table's definition, run on an empty file, makes the same table: every part of its
/// structure, and the definition itself, come out as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_definition_makes_the_same_table_again() {
    let place = Place::new();
    let first = made(&place, "f.duckdb", &format!("{BEFORE_TABLES}{TABLES}")).await;
    let mut structures: Vec<Structure> = Vec::new();
    let mut again = BEFORE_TABLES.to_owned();
    let mut triggers = String::new();
    for theirs in THEIRS {
        let s = first.structure(&table(theirs)).await.unwrap();
        // One can only be made once every table it names is there.
        let (made, after) = match s.triggers.first() {
            Some(t) => s.ddl.split_once(&t.definition).unwrap(),
            None => (s.ddl.as_str(), ""),
        };
        // DuckDB itself can't read back what it writes of a schema called that.
        again.push_str(&made.replace("CREATE TABLE \"temp\".", "CREATE TABLE f.\"temp\"."));
        if let Some(t) = s.triggers.first() {
            triggers.push_str(&format!("{}{after}", t.definition));
        }
        again.push('\n');
        structures.push(s);
    }
    // In a file of the same name, as some of it is named in full.
    std::fs::create_dir(place.at("again")).unwrap();
    let second = made(&place, "again/f.duckdb", &format!("{again}{triggers}")).await;
    for (theirs, before) in THEIRS.into_iter().zip(&structures) {
        let after = second.structure(&table(theirs)).await.unwrap();
        assert_eq!(&after, before, "{theirs:?}");
    }
    assert_eq!(first.schema_mark().await.unwrap(), second.schema_mark().await.unwrap());
}

/// Each thing in the lists is found in the definition, on a line that's about it.
#[tokio::test(flavor = "multi_thread")]
async fn every_line_is_known_for_what_it_defines() {
    let place = Place::new();
    let driver = made(&place, "f.duckdb", &format!("{BEFORE_TABLES}{TABLES}")).await;
    for theirs in THEIRS {
        let s = driver.structure(&table(theirs)).await.unwrap();
        let lines: Vec<&str> = s.ddl.split('\n').collect();
        assert_eq!(lines.len(), s.lines.len(), "{theirs:?}");
        if theirs.2 {
            assert!(s.is_view && s.indexes.is_empty() && !s.columns.is_empty(), "{theirs:?}");
            continue;
        }
        let of = |item: Item| s.lines_of(item).map(|at| lines[at]).collect::<Vec<_>>().join("\n");
        for (i, c) in s.columns.iter().enumerate() {
            let first = s.lines_of(Item::Column(i)).next().map(|at| lines[at].trim_start());
            // DuckDB quotes some that needn't be.
            let written = [c.name.clone(), Dialect::Duckdb.quote(&c.name)];
            assert!(
                first.is_some_and(|l| written.iter().any(|name| l.starts_with(name))),
                "{theirs:?}: {}: {first:?}",
                c.name
            );
            assert!(first.unwrap().contains(&c.type_name), "{}: {first:?}", c.name);
        }
        for (i, index) in s.indexes.iter().enumerate() {
            let says = match index.kind {
                IndexKind::PrimaryKey => "PRIMARY KEY",
                IndexKind::UniqueKey => "UNIQUE",
                IndexKind::Index => " INDEX ",
            };
            assert!(of(Item::Index(i)).contains(says), "{theirs:?}: {index:?}");
        }
        for (i, key) in s.foreign_keys.iter().enumerate() {
            assert!(of(Item::ForeignKey(i)).contains("REFERENCES"), "{theirs:?}: {key:?}");
        }
        for (i, check) in s.checks.iter().enumerate() {
            assert!(of(Item::Check(i)).contains("CHECK"), "{theirs:?}: {check:?}");
        }
        for (i, trigger) in s.triggers.iter().enumerate() {
            assert!(of(Item::Trigger(i)).contains(&trigger.name), "{theirs:?}: {trigger:?}");
        }
    }
}

/// The awkward table, part by part.
#[tokio::test(flavor = "multi_thread")]
async fn a_structure_tells_each_part_as_it_is() {
    let place = Place::new();
    let driver = made(&place, "f.duckdb", &format!("{BEFORE_TABLES}{TABLES}")).await;
    let s = driver.structure(&table(THEIRS[1])).await.unwrap();
    let column = |name: &str| s.columns.iter().find(|c| c.name == name).unwrap();
    assert_eq!(s.columns.len(), 14);
    assert!(column("id").primary_key && !column("id").nullable && !column("Full Name").nullable);
    assert!(!column("select").primary_key && column("select").nullable);
    assert_eq!(column("twice").automatic, Some("generated"));
    assert_eq!(column("twice").default, None, "what it's worked out from isn't a default");
    assert_eq!(column("mood").type_name, "ENUM('a,b', 'c)', 'it''s')");
    assert!(column("Full Name").default.as_deref().unwrap().contains("'a, (b) \"c\" ''d'' -- e'"));
    let covers: Vec<(IndexKind, Vec<&str>, bool)> =
        s.indexes.iter().map(|i| (i.kind, i.covers.iter().map(String::as_str).collect(), i.unique)).collect();
    assert_eq!(covers.len(), 4, "{covers:?}");
    for wanted in [
        (IndexKind::PrimaryKey, vec!["id"], true),
        (IndexKind::UniqueKey, vec!["Full Name", "select"], true),
        (IndexKind::Index, vec!["seen", "select"], false),
        (IndexKind::Index, vec!["id"], true),
    ] {
        assert!(covers.contains(&wanted), "{wanted:?}: {covers:?}");
    }
    assert_eq!(s.checks.len(), 4);
    let on: Vec<Option<&str>> = s.checks.iter().map(|c| c.column.as_deref()).collect();
    assert_eq!(on.iter().filter(|c| **c == Some("select")).count(), 1, "{on:?}");
    let [plan] = s.foreign_keys.as_slice() else { panic!("{:?}", s.foreign_keys) };
    assert_eq!(
        (plan.columns.as_slice(), plan.target_label.as_str()),
        (["plan".to_owned()].as_slice(), "plans")
    );
    // Who points here, and what reads it.
    let [visits] = s.referenced_by.as_slice() else { panic!("{:?}", s.referenced_by) };
    assert_eq!(
        (visits.label.as_str(), visits.columns.as_slice()),
        ("visits", ["person".to_owned()].as_slice())
    );
    let views: Vec<&str> = s.views.iter().map(|v| v.label.as_str()).collect();
    assert_eq!(views, ["app.latest (2)", "names"]);
    let shipped = driver.structure(&table(THEIRS[4])).await.unwrap();
    assert_eq!(shipped.foreign_keys[0].target_columns, ["id", "line"]);
    let plans = driver.structure(&table(THEIRS[0])).await.unwrap();
    assert_eq!(plans.triggers[0].timing, "AFTER");
    assert_eq!((plans.triggers[0].events.as_str(), plans.triggers[0].each_row), ("INSERT", false));
    assert!(plans.ddl.contains("COMMENT ON TABLE plans IS 'what''s sold; -- all of it';"), "{}", plans.ddl);
    assert_eq!(plans.columns[1].comment.as_deref(), Some("as printed"));
}

/// A table that's gone, or never was, is said to be, whatever was asked of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_table_that_s_gone_says_so() {
    let place = Place::new();
    let driver = made(&place, "f.duckdb", "CREATE TABLE t(a INTEGER)").await;
    let gone = table(("app", "it's", false));
    let said = driver.structure(&gone).await.unwrap_err();
    assert_eq!(said.message, "app.it's isn't there any more");
    let Err(said) = driver.columns_and_key(&gone).await else { panic!() };
    assert_eq!(said.message, "app.it's isn't there any more");
}

// ---- Macros and sequences ------------------------------------------------------------------------

const MACROS: &str = r#"
    CREATE SCHEMA app;
    CREATE TABLE t AS SELECT i AS a, 'n' || i AS "the, name" FROM range(5) r(i);
    CREATE MACRO plain() AS 42;
    CREATE MACRO added(a, b := 10) AS a + b;
    CREATE MACRO typed(a INTEGER, b VARCHAR := 'x, (y) := ''z''') AS b || a;
    CREATE MACRO app."odd, (m)"("the arg", "select" := [1, 2]) AS "the arg" + len("select");
    CREATE MACRO many(a) AS a, (a, b) AS a + b, (a, b, c, d := 3) AS a + b + c + d;
    CREATE MACRO rows_from(least := 2) AS TABLE SELECT * FROM t WHERE a >= least;
    CREATE MACRO app.both(n) AS TABLE (SELECT n AS only), (n, m) AS TABLE (SELECT n + m AS only);
    COMMENT ON MACRO plain IS 'the answer';
"#;

async fn told(driver: &DuckDriver) -> Vec<(Object, Routine)> {
    let mut all = Vec::new();
    for object in driver.routines().await.unwrap() {
        if object.kind != Kind::Sequence {
            let routine = driver.routine(&object).await.unwrap();
            all.push((object, routine));
        }
    }
    all
}

/// Each macro's definition makes it again, defaults, types and every way of calling it, and
/// what Call writes runs as it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_macro_s_definition_makes_it_again_and_its_call_runs() {
    let place = Place::new();
    let driver = made(&place, "f.duckdb", MACROS).await;
    let before = told(&driver).await;
    let titles: Vec<String> = before.iter().map(|(o, _)| o.title()).collect();
    for wanted in ["plain", "added", "typed", "rows_from", "app.odd, (m)"] {
        assert_eq!(titles.iter().filter(|t| t.starts_with(wanted)).count(), 1, "{wanted}: {titles:?}");
    }
    assert_eq!(titles.iter().filter(|t| t.starts_with("many")).count(), 3, "{titles:?}");
    assert_eq!(titles.iter().filter(|t| t.starts_with("app.both")).count(), 2, "{titles:?}");

    let mut console = driver.console().await.unwrap();
    for (object, routine) in &before {
        assert_eq!(
            routine.source, "rebuilt from duckdb_functions",
            "{}: its defaults are unknown",
            object.label
        );
        let call = &routine.call.as_ref().unwrap().sql;
        let ran = console.run(call, None).await;
        assert!(ran.is_ok(), "{call}: {ran:?}");
        // As Edit opens it, run over what's there.
        let edit = routine.open_sql.as_ref().unwrap();
        console.run(edit, None).await.unwrap_or_else(|e| panic!("{edit}: {e:?}"));
    }
    let after = told(&driver).await;
    for ((object, before), (_, after)) in before.iter().zip(&after) {
        assert_eq!(after.definition, before.definition, "{}", object.label);
        assert_eq!(after.args, before.args, "{}", object.label);
        assert_eq!(after.call.as_ref().map(|c| &c.sql), before.call.as_ref().map(|c| &c.sql));
    }
    // They still give what they did.
    for (sql, gives) in [
        ("SELECT plain()", "42"),
        ("SELECT added(1)", "11"),
        ("SELECT typed(7)", "x, (y) := 'z'7"),
        ("SELECT app.\"odd, (m)\"(5)", "7"),
        ("SELECT many(1, 2)", "3"),
        ("SELECT many(1)", "1"),
        ("SELECT many(1, 1, 1)", "6"),
        ("SELECT count(*) FROM rows_from()", "3"),
        ("SELECT * FROM app.both(1, 2)", "3"),
    ] {
        let out = console.run(sql, None).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(out.rows[0][0].as_deref(), Some(gives), "{sql}");
    }
}

/// What a sequence says it'll give next is what it gives.
#[tokio::test(flavor = "multi_thread")]
async fn a_sequence_s_next_value_is_the_one_it_gives() {
    let make = "CREATE SCHEMA app;
        CREATE SEQUENCE usual;
        CREATE SEQUENCE app.\"odd, 's\" START 7 INCREMENT 5;
        CREATE SEQUENCE falling INCREMENT -3 MINVALUE -10 MAXVALUE 10 START 4;
        CREATE SEQUENCE few MINVALUE 1 MAXVALUE 3;
        CREATE SEQUENCE turning MINVALUE 2 MAXVALUE 4 CYCLE;
        CREATE SEQUENCE falling_round INCREMENT -2 MINVALUE 1 MAXVALUE 5 START 5 CYCLE;
        CREATE TABLE used(a INTEGER DEFAULT nextval('app.\"odd, ''s\"'), b INTEGER DEFAULT nextval('usual'))";
    let place = Place::new();
    let path = place.make("f.duckdb", make);
    // Given out in turns, and again once the file's been closed and opened.
    for opening in 0..2 {
        let driver = duckdb_driver::open(&path, true).await.unwrap();
        let list = driver.routines().await.unwrap();
        assert_eq!(list.len(), 6, "{list:?}");
        let mut console = driver.console().await.unwrap();
        for object in &list {
            let named = Dialect::Duckdb.in_schema(Some(&object.schema), &object.name);
            let ask = format!("SELECT nextval({})", Dialect::Duckdb.text_literal(&named));
            for turn in 0..4 {
                let says = driver.sequence(object).await.unwrap().next;
                let gives = console.run(&ask, None).await;
                match says {
                    Some(next) => {
                        let gives = gives.unwrap_or_else(|e| panic!("{ask}: {e:?}"));
                        assert_eq!(
                            gives.rows[0][0].as_deref(),
                            Some(next.to_string().as_str()),
                            "{named}, opening {opening}, turn {turn}"
                        );
                    }
                    None => assert!(gives.is_err(), "{named} had one left: {gives:?}"),
                }
            }
        }
        drop(console);
        driver.close().await;
    }
    let driver = duckdb_driver::open(&path, false).await.unwrap();
    let list = driver.routines().await.unwrap();
    let odd = list.iter().find(|o| o.name == "odd, 's").unwrap();
    let odd = driver.sequence(odd).await.unwrap();
    assert_eq!(odd.used_by.iter().map(|u| u.label.as_str()).collect::<Vec<_>>(), ["used.a"]);
}
