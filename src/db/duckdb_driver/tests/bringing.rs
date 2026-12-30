//! Bringing a file's rows in: all of them land or none does, whatever stops it, each value is
//! what the file says, and a row DuckDB won't have is named.

use std::sync::atomic::{AtomicBool, Ordering};

use super::changing::{AS_THEY_WERE, D, Open, PLANS, SHOP, afresh, session};
use super::*;
use crate::db::browse::TableRef;
use crate::db::bytes::Takes;
use crate::db::import::{self, Column, Conflict, Load, Refused, present};
use crate::db::{Session, structure};
use crate::export::{Column as Out, Format, Kind, Options, Writer};
use crate::import::{NullIs, records};

/// Nobody stops it.
static GO: AtomicBool = AtomicBool::new(false);

fn table(schema: Option<&str>, name: &str) -> TableRef {
    TableRef { schema: schema.map(str::to_owned), name: name.into(), is_view: false }
}

fn row(values: &[&str]) -> Vec<Option<String>> {
    // NULL as the word, for short.
    values.iter().map(|v| (*v != "NULL").then(|| (*v).to_owned())).collect()
}

/// Into the plans, each row `id name seats` numbered as a spreadsheet does under a header.
fn plans(rows: &[&str]) -> Load {
    Load {
        table: table(Some("main"), "plans"),
        create: None,
        columns: vec!["id".into(), "name".into(), "seats".into()],
        key: vec!["id".into()],
        conflict: Conflict::Stop,
        rows: (2..).zip(rows.iter().map(|r| row(&r.split(' ').collect::<Vec<_>>()))).collect(),
    }
}

/// `count` new plans, from id 10 on.
fn many(count: usize) -> Load {
    let rows: Vec<String> = (10..10 + count).map(|i| format!("{i} plan{i} 1")).collect();
    plans(&rows.iter().map(String::as_str).collect::<Vec<_>>())
}

async fn write(session: &Session, load: &Load) -> Result<u64, Refused> {
    import::write(session, load, &GO, |_| {}).await
}

/// How a table takes its columns' values, by their types.
async fn columns_of(session: &Session, table: &TableRef) -> Vec<Column> {
    let there = structure::structure(session, table).await.unwrap().columns;
    there.iter().map(|c| Column { takes: D.takes(&c.type_name), ..Column::from(c.name.as_str()) }).collect()
}

const COUNT: &str = "SELECT count(*) FROM plans";

// ---- All or nothing -----------------------------------------------------------------------

#[tokio::test]
async fn rows_go_in_together_and_in_order() {
    let file = Open::of("f.duckdb", SHOP).await;
    let seen = Mutex::new(Vec::new());
    let load = many(1200);
    let n = import::write(&file.session, &load, &GO, |done| seen.lock().unwrap().push(done)).await.unwrap();
    assert_eq!(n, 1200);
    assert_eq!(*seen.lock().unwrap(), [500, 1000, 1200]);
    // The other three, then these as the file has them.
    let ordered = "SELECT string_agg(id, ' ') = (SELECT '1 2 3 ' || string_agg(i, ' ') FROM range(10, 1210) r(i)) \
                   FROM (SELECT id FROM plans ORDER BY rowid)";
    assert_eq!(file.one(ordered), "true");
    assert_eq!(file.after(COUNT).await, "1203", "and in the file");
}

/// The row is named wherever it is, first or last of an INSERT or far into the file, and what
/// went in before it is gone.
#[tokio::test]
async fn a_row_that_s_refused_is_named_and_nothing_is_kept() {
    let mut file = Open::of("f.duckdb", SHOP).await;
    for at in [0, 1, 499, 500, 777, 999, 1000, 1199] {
        let mut load = many(1200);
        load.rows[at].1[2] = Some("0".into());
        let seen = Mutex::new(Vec::new());
        let refused = import::write(&file.session, &load, &GO, |done| seen.lock().unwrap().push(done))
            .await
            .unwrap_err();
        assert_eq!(refused.row, Some(at as u64 + 2), "{refused:?}");
        assert!(refused.message.starts_with("Constraint Error: CHECK constraint failed"), "{refused:?}");
        assert!(!refused.stopped);
        assert_eq!(file.one(PLANS), AS_THEY_WERE, "{at}");
        // How far it's come never goes back, though it starts again to find the row.
        let seen = seen.into_inner().unwrap();
        assert!(seen.is_sorted_by(|a, b| a < b) && seen.last().is_none_or(|n| *n <= at as u64), "{seen:?}");
    }
    for (row, why) in [
        ("4 growth 1", "Duplicate key \"name: growth\" violates unique constraint"),
        ("1 other 1", "Duplicate key \"id: 1\" violates primary key constraint"),
        ("4 NULL 1", "NOT NULL constraint failed: \"plans\".\"name\""),
        ("4 other many", "Could not convert string 'many' to INT32"),
        ("4 other 99999999999", "Could not convert string '99999999999' to INT32"),
    ] {
        let refused = write(&file.session, &plans(&["5 five 5", row])).await.unwrap_err();
        assert_eq!(refused.row, Some(3), "{refused:?}");
        assert!(refused.message.contains(why), "{row}: {refused:?}");
        // Nor is the table of ours it goes by way of anybody's to see.
        assert!(!refused.message.contains("ottosql"), "{refused:?}");
    }
    // The connections beside it are as they were.
    file.run("INSERT INTO plans VALUES (4, 'team', 5)").await.unwrap();
    assert_eq!(write(&file.session, &plans(&["5 five 5"])).await.unwrap(), 1);
    assert_eq!(file.after(COUNT).await, "5");
}

/// What isn't about a row says so without one.
#[tokio::test]
async fn what_isn_t_a_row_s_fault_names_none() {
    let file = Open::of("f.duckdb", SHOP).await;
    let mut load = plans(&["4 team 5"]);
    load.table = table(Some("main"), "nowhere");
    let refused = write(&file.session, &load).await.unwrap_err();
    assert!(refused.row.is_none() && refused.message.contains("nowhere does not exist"), "{refused:?}");
    let mut load = plans(&["4 team 5"]);
    load.columns[2] = "chairs".into();
    let refused = write(&file.session, &load).await.unwrap_err();
    assert!(refused.row.is_none() && refused.message.contains("chairs"), "{refused:?}");
    let mut load = plans(&["4 team 5"]);
    load.create = Some("CREATE TABLE plans (id INTEGER)".into());
    let refused = write(&file.session, &load).await.unwrap_err();
    assert!(refused.row.is_none() && refused.message.contains("already exists"), "{refused:?}");
    assert_eq!(file.after(PLANS).await, AS_THEY_WERE);
}

/// Stop, however far it is, keeps nothing, and it's quick.
#[tokio::test(flavor = "multi_thread")]
async fn stopped_it_keeps_nothing() {
    let file = Open::of("f.duckdb", SHOP).await;
    let load = many(5000);
    for after in [0, 500, 3000, 5000] {
        let stop = AtomicBool::new(after == 0);
        let stopped = import::write(&file.session, &load, &stop, |done| {
            if done >= after {
                stop.store(true, Ordering::Relaxed);
            }
        })
        .await
        .unwrap_err();
        assert!(stopped.stopped && stopped.row.is_none(), "{after}: {stopped:?}");
        assert_eq!(file.one(PLANS), AS_THEY_WERE, "{after}");
    }
    // A new table goes as well, with what numbers it.
    let mut load = many(5000);
    load.table = table(None, "fresh");
    load.key.clear();
    load.create = Some(
        "CREATE SEQUENCE fresh_n_seq;\nCREATE TABLE fresh (n BIGINT DEFAULT nextval('fresh_n_seq'), \
         id INTEGER, name VARCHAR, seats INTEGER)"
            .into(),
    );
    let stop = AtomicBool::new(false);
    import::write(&file.session, &load, &stop, |_| stop.store(true, Ordering::Relaxed)).await.unwrap_err();
    let left = "SELECT (SELECT count(*) FROM duckdb_tables()) + (SELECT count(*) FROM duckdb_sequences())";
    assert_eq!(file.one(left), "1", "only the plans");
    assert_eq!(write(&file.session, &load).await.unwrap(), 5000);
    assert_eq!(file.after("SELECT count(*) || ' ' || max(n) FROM fresh WHERE n = id - 9").await, "5000 5000");
}

/// The window's gone in the middle of it: the thread that writes finds nobody there, keeps
/// nothing and lets go of the file.
#[tokio::test(flavor = "multi_thread")]
async fn let_go_of_it_keeps_nothing() {
    let file = Open::of("f.duckdb", SHOP).await;
    let (load, half) = (many(200_000), tokio::sync::Notify::new());
    let progress = |done| {
        if done >= 20_000 {
            half.notify_one();
        }
    };
    tokio::select! {
        done = import::write(&file.session, &load, &GO, progress) => panic!("it ended first: {done:?}"),
        () = half.notified() => {}
    }
    let Open { place, path, session, tab } = file;
    tab.discard();
    session.close().await;
    let since = Instant::now();
    while engine::has(&path) {
        assert!(since.elapsed() < PROMPTLY, "it's still held");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(place.files(), ["f.duckdb"]);
    assert_eq!(afresh(&path, PLANS), AS_THEY_WERE);
}

/// The app dies in the middle of one: none of it is there, and what was before is.
#[test]
fn a_crash_in_the_middle_keeps_nothing_of_it() {
    let place = Place::new();
    let path = place.make("f.duckdb", SHOP);
    assert_eq!(others_say("import and crash", &path), "half-way");
    let conn = reading(&path);
    assert_eq!(one(&conn, "SELECT count(*) FROM plans").unwrap(), "1003", "the one before it is whole");
    drop(conn);
    drop(engine::open(&path, true).unwrap());
    assert_eq!(place.files(), ["f.duckdb"]);
    assert_eq!(afresh(&path, COUNT), "1003");
}

/// [`the_other_program`]'s: one import done, and another it dies in.
pub(super) fn import_and_crash(path: &Path) {
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let session = session(path).await;
        write(&session, &many(1000)).await.unwrap();
        let mut load = many(100_000);
        load.rows.drain(..1000);
        let _ = import::write(&session, &load, &GO, |done| {
            if done >= 50_000 {
                println!("OTHER: half-way");
                std::process::abort();
            }
        })
        .await;
    });
}

// ---- Rows that are there already ------------------------------------------------------------

#[tokio::test]
async fn a_row_already_there_is_skipped_or_updated() {
    let file = Open::of("f.duckdb", SHOP).await;
    let mut load = plans(&["2 bigger 20", "4 team 5"]);
    load.conflict = Conflict::Skip;
    assert_eq!(write(&file.session, &load).await.unwrap(), 2);
    assert_eq!(file.one(PLANS), "1 starter 3, 2 growth 10, 3 scale 0, 4 team 5");
    load.conflict = Conflict::Update;
    assert_eq!(write(&file.session, &load).await.unwrap(), 2);
    assert_eq!(file.one(PLANS), "1 starter 3, 2 bigger 20, 3 scale 0, 4 team 5", "its unique name too");
    // Only what the file has: the seats stay.
    let mut load = plans(&["1 basic", "5 five"]);
    load.columns.pop();
    load.conflict = Conflict::Update;
    write(&file.session, &load).await.unwrap();
    assert_eq!(file.one(PLANS), "1 basic 3, 2 bigger 20, 3 scale 0, 4 team 5, 5 five 0");
    // By another unique column, and a name that's another row's is still refused.
    let mut load = plans(&["1 basic 30"]);
    load.columns.remove(0);
    load.rows[0].1.remove(0);
    load.key = vec!["name".into()];
    load.conflict = Conflict::Update;
    write(&file.session, &load).await.unwrap();
    let mut load = plans(&["2 bigger 21", "1 team 1"]);
    load.conflict = Conflict::Update;
    let refused = write(&file.session, &load).await.unwrap_err();
    assert_eq!(refused.row, Some(3), "{refused:?}");
    assert_eq!(file.after(PLANS).await, "1 basic 30, 2 bigger 20, 3 scale 0, 4 team 5, 5 five 0");
}

/// DuckDB changes some columns by deleting the row and adding it again, which a key pointing at
/// it refuses, though the file has what's there already. What to do is said, and works.
#[tokio::test]
async fn updating_a_row_others_point_at_says_which_columns_can_t_be() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE plans (id INTEGER PRIMARY KEY, name VARCHAR UNIQUE, seats INTEGER);
         INSERT INTO plans VALUES (1, 'starter', 3), (2, 'growth', 10);
         CREATE TABLE people (id INTEGER, plan INTEGER REFERENCES plans(id)); INSERT INTO people VALUES (7, 1);",
    )
    .await;
    let mut load = plans(&["2 growth 11", "1 starter 4"]);
    load.conflict = Conflict::Update;
    let refused = write(&file.session, &load).await.unwrap_err();
    assert_eq!(refused.row, Some(3), "only the one that's pointed at");
    assert!(refused.message.starts_with("Rows in another table point at this one"), "{refused:?}");
    assert!(refused.message.contains("Leave those columns out"), "{refused:?}");
    load.columns.remove(1);
    load.rows.iter_mut().for_each(|(_, row)| drop(row.remove(1)));
    write(&file.session, &load).await.unwrap();
    // One pointed at that isn't there is refused by name too.
    let people = Load {
        table: table(Some("main"), "people"),
        columns: vec!["id".into(), "plan".into()],
        key: vec![],
        conflict: Conflict::Stop,
        rows: vec![(2, row(&["8", "2"])), (3, row(&["9", "NULL"])), (4, row(&["10", "5"]))],
        create: None,
    };
    let refused = write(&file.session, &people).await.unwrap_err();
    assert_eq!(refused.row, Some(4), "{refused:?}");
    assert!(refused.message.contains("does not exist in the referenced table"), "{refused:?}");
    assert_eq!(file.after(PLANS).await, "1 starter 4, 2 growth 11");
}

/// DuckDB won't have two rows in one INSERT where one points at the other, and will in two.
#[tokio::test]
async fn rows_that_point_at_each_other_go_in() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE staff (id INTEGER PRIMARY KEY, boss INTEGER REFERENCES staff(id));",
    )
    .await;
    // The first 600 on their own, then each under the one before.
    let rows = (0..1300u64).map(|i| {
        let boss = (i >= 600).then(|| (i - 1).to_string());
        (i + 2, vec![Some(i.to_string()), boss])
    });
    let mut load = Load {
        table: table(Some("main"), "staff"),
        create: None,
        columns: vec!["id".into(), "boss".into()],
        key: vec!["id".into()],
        conflict: Conflict::Stop,
        rows: rows.collect(),
    };
    let seen = Mutex::new(Vec::new());
    let n = import::write(&file.session, &load, &GO, |done| seen.lock().unwrap().push(done)).await.unwrap();
    assert_eq!((n, file.one("SELECT count(*) FROM staff WHERE boss = id - 1").as_str()), (1300, "700"));
    assert_eq!(*seen.lock().unwrap(), [500, 1000, 1300]);
    // One before the row it points at can't, as it would be on its own.
    load.rows = vec![(2, row(&["2001", "2000"])), (3, row(&["2000", "NULL"]))];
    assert_eq!(write(&file.session, &load).await.unwrap_err().row, Some(2));
    assert_eq!(file.after("SELECT count(*) FROM staff").await, "1300");
}

// ---- Beside other work ----------------------------------------------------------------------

/// What a query tab hasn't committed isn't lost, nor what's imported: whichever is second is
/// told so.
#[tokio::test]
async fn an_import_and_a_query_tab_don_t_lose_each_other_s_rows() {
    let mut file = Open::of("f.duckdb", SHOP).await;
    // The same row, changed in the tab.
    file.run("BEGIN").await.unwrap();
    file.run("UPDATE plans SET seats = 4 WHERE id = 1").await.unwrap();
    let mut seats = plans(&["1 starter 40"]);
    seats.conflict = Conflict::Update;
    let whole = Load { columns: seats.columns.clone(), rows: seats.rows.clone(), ..plans(&[]) };
    seats.columns.remove(1);
    seats.rows[0].1.remove(1);
    let in_the_way = "Another tab or window is changing the same table. Commit or roll back there first.";
    assert_eq!(write(&file.session, &seats).await.unwrap_err().message, in_the_way);
    // Rows of its own go in beside it, and both are kept.
    write(&file.session, &plans(&["4 team 5"])).await.unwrap();
    file.run("COMMIT").await.unwrap();
    assert_eq!(file.one(PLANS), "1 starter 4, 2 growth 10, 3 scale 0, 4 team 5");
    // With its unique name among them DuckDB lets both through, as it takes the row out and
    // puts it in again: what's there is as if the tab had been done first.
    file.run("BEGIN").await.unwrap();
    file.run("UPDATE plans SET seats = 6 WHERE id = 1").await.unwrap();
    write(&file.session, &Load { conflict: Conflict::Update, ..whole }).await.unwrap();
    file.run("COMMIT").await.unwrap();
    assert_eq!(file.one(PLANS), "1 starter 40, 2 growth 10, 3 scale 0, 4 team 5");
    // The table itself, changed in the tab, or gone.
    for sql in ["ALTER TABLE plans ADD COLUMN note VARCHAR", "DROP TABLE plans"] {
        file.run("BEGIN").await.unwrap();
        file.run(sql).await.unwrap();
        let refused = write(&file.session, &plans(&["5 five 5"])).await.unwrap_err();
        assert_eq!((refused.message.as_str(), refused.row), (in_the_way, None), "{sql}");
        file.run("ROLLBACK").await.unwrap();
    }
    // A new one, made in the tab as well.
    let new = "CREATE TABLE fresh (id INTEGER, name VARCHAR, seats INTEGER)";
    file.run("BEGIN").await.unwrap();
    file.run(new).await.unwrap();
    let mut fresh = plans(&["5 five 5"]);
    fresh.table = table(None, "fresh");
    fresh.create = Some(new.into());
    assert_eq!(write(&file.session, &fresh).await.unwrap_err().message, in_the_way);
    file.run("ROLLBACK").await.unwrap();
    write(&file.session, &fresh).await.unwrap();
    // The same new key in both: the second to commit is refused.
    file.run("BEGIN").await.unwrap();
    file.run("INSERT INTO plans VALUES (5, 'mine', 1)").await.unwrap();
    write(&file.session, &plans(&["5 five 5"])).await.unwrap();
    file.run("COMMIT").await.unwrap_err();
    let now = "1 starter 40, 2 growth 10, 3 scale 0, 4 team 5, 5 five 5";
    assert_eq!(file.after(PLANS).await, now);
}

/// The grid goes on being read while rows go in, and has none of them until all are.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_sees_half_of_it() {
    let file = Open::of("f.duckdb", SHOP).await;
    let (load, over) = (many(100_000), AtomicBool::new(false));
    let looking = async {
        let mut found = Vec::new();
        while !over.load(Ordering::Relaxed) {
            let rows = file.session.driver().lookup(COUNT.into()).await.unwrap();
            found.push(rows[0][0].clone());
        }
        found
    };
    let writing = async {
        write(&file.session, &load).await.unwrap();
        over.store(true, Ordering::Relaxed);
    };
    let ((), found) = tokio::join!(writing, looking);
    assert!(found.len() > 5, "{found:?}");
    assert!(found.iter().all(|n| n == "3" || n == "100003"), "{found:?}");
    assert_eq!(file.after(COUNT).await, "100003");
}

#[tokio::test]
async fn the_side_that_reads_and_a_file_opened_to_read_take_none() {
    let file = Open::of("f.duckdb", SHOP).await;
    let mut new = plans(&["4 team 5"]);
    new.table = table(None, "fresh");
    new.create = Some("CREATE TABLE fresh (id INTEGER, name VARCHAR, seats INTEGER)".into());
    let reader = file.session.read_only();
    for load in [&plans(&["4 team 5"]), &new] {
        let refused = reader.as_session().driver().import(load, &GO, &|_| {}).await.unwrap_err();
        assert!(refused.message.contains("read-only"), "{refused:?}");
    }
    reader.close().await;
    let Open { place, path, session, tab } = file;
    tab.discard();
    session.close().await;
    let session = Session::over(crate::db::duckdb_driver::open(&path, false).await.unwrap());
    for load in [&plans(&["4 team 5"]), &new] {
        // In the window's words, and by DuckDB with no check of ours in front.
        assert_eq!(write(&session, load).await.unwrap_err().message, crate::db::READ_ONLY);
        let refused = session.driver().import(load, &GO, &|_| {}).await.unwrap_err();
        assert!(refused.message.contains("read-only"), "{refused:?}");
    }
    session.close().await;
    assert_eq!(place.files(), ["f.duckdb"]);
    assert_eq!(afresh(&path, PLANS), AS_THEY_WERE);
}

// ---- What the values are ----------------------------------------------------------------------

/// Every type DuckDB has at its ends, written to a CSV file as the app's export does and brought
/// in again: the same values, not only the same letters. All but those whose text doesn't say
/// what they are, which the window doesn't offer to bring in.
#[tokio::test(flavor = "multi_thread")]
async fn every_type_comes_back_from_a_file_as_it_was() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE had AS SELECT row_number() OVER () AS k, t.* FROM test_all_types() t;
         UPDATE had SET timestamp_tz = NULL, timestamptz_array = NULL WHERE k = 2;
         ALTER TABLE had ADD COLUMN by_name MAP(VARCHAR, INTEGER); ALTER TABLE had ADD COLUMN words VARCHAR;
         ALTER TABLE had ADD COLUMN bytes BLOB; ALTER TABLE had ADD COLUMN j JSON;
         UPDATE had SET by_name = MAP {'a, b': 1, 'it''s': NULL}, words = 'a,\"b\"' || chr(10) || ' c\\x41',
             bytes = '0xAB'::BLOB, j = '{\"a\": [1, null]}' WHERE k = 1;
         UPDATE had SET words = '', bytes = '' WHERE k = 2;
         UPDATE had SET words = 'NULL', bytes = ' 0xAB'::BLOB WHERE k = 3;
         CREATE TABLE has AS FROM had LIMIT 0;",
    )
    .await;
    let (info, shape) = file.table("main", "had").await;
    let kinds = shape.columns.iter().map(|c| Out::new(&c.name, Kind::of(&c.type_name, c.is_binary())));
    let mut out =
        Writer::new(Vec::new(), Options { format: Format::Csv, ..Default::default() }, D, kinds.collect())
            .unwrap();
    let rows = crate::db::export::Rows::Table {
        table: info.table.clone(),
        shape: shape.clone(),
        view: Default::default(),
        offset: 0,
        limit: None,
    };
    crate::db::export::read(&file.session.read_only(), &rows, &Stop::new(), |row| {
        out.row(&row).unwrap();
        Ok(())
    })
    .await
    .unwrap();
    let csv = String::from_utf8(out.finish().unwrap()).unwrap();
    let mut rows = records(&csv, crate::export::Separator::Comma, NullIs::Empty, 0);
    let names = rows.remove(0);
    assert_eq!(rows.len(), 3);
    let into = table(Some("main"), "has");
    let columns = columns_of(&file.session, &into).await;
    assert!(names.iter().zip(&columns).all(|(n, c)| n.as_deref() == Some(&*c.name)) && names.len() > 50);
    let mixed: Vec<usize> =
        (0..columns.len()).filter(|&i| D.mixes_types(&shape.columns[i].type_name)).collect();
    assert_eq!(mixed.iter().map(|&i| &*columns[i].name).collect::<Vec<_>>(), ["union"]);
    let kept = |i: &usize| !mixed.contains(i);
    let load =
        Load {
            table: into,
            create: None,
            rows: (2..)
                .zip(rows.into_iter().map(|row| {
                    row.into_iter().enumerate().filter(|(i, _)| kept(i)).map(|(_, v)| v).collect()
                }))
                .collect(),
            columns: columns.into_iter().enumerate().filter(|(i, _)| kept(i)).map(|(_, c)| c).collect(),
            key: vec![],
            conflict: Conflict::Stop,
        };
    write(&file.session, &load).await.unwrap_or_else(|r| panic!("{r:?}\n{csv}"));
    for column in shape.columns.iter().filter(|c| c.name != "union") {
        let c = D.quote(&column.name);
        let differ = file.one(&format!(
            "SELECT count(*) FROM had JOIN has USING (k) \
             WHERE had.{c} IS DISTINCT FROM has.{c} OR typeof(had.{c}) <> typeof(has.{c})"
        ));
        assert_eq!(differ, "0", "{} {}\n{csv}", column.name, column.type_name);
    }
    assert_eq!(file.one("SELECT hex(bytes) FROM has WHERE k = 1"), "30784142", "the letters 0xAB");
}

/// Text goes in to the letter, whatever's in it and however long, and so does what looks like SQL.
#[tokio::test]
async fn text_goes_in_to_the_letter() {
    let file = Open::of("f.duckdb", "CREATE TABLE t (id INTEGER, v VARCHAR, short VARCHAR(3))").await;
    let long = "né 😀 ".repeat(300_000);
    let texts = [
        "",
        "a\0b\0",
        "'); DROP TABLE t; --",
        "?",
        "$1",
        "NULL",
        " lead ",
        "tab\tline\r\n",
        "\\x41 \\n",
        &long,
    ];
    let load = Load {
        table: table(Some("main"), "t"),
        create: None,
        columns: vec!["id".into(), "v".into(), "short".into()],
        key: vec![],
        conflict: Conflict::Stop,
        rows: (0..)
            .zip(texts)
            .map(|(i, v)| (i, vec![Some(i.to_string()), Some(v.to_owned()), Some("longer".into())]))
            .collect(),
    };
    write(&file.session, &load).await.unwrap();
    let conn = engine::open(&file.path, true).unwrap().connect().unwrap();
    let mut asked = conn.raw().prepare("SELECT v FROM t ORDER BY id").unwrap();
    let kept: Vec<String> = asked.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    assert!(kept == texts, "{:?}", kept.iter().map(|k| k.chars().take(20).collect::<String>()));
    assert_eq!(
        file.one("SELECT count(*) FROM t WHERE short = 'longer'"),
        "10",
        "it doesn't keep to a length"
    );
}

/// An empty cell is NULL in every kind of column, a UNION too, which DuckDB makes hold NULL as
/// text when it's given that: neither `IS NULL` nor what the cell said.
#[tokio::test]
async fn an_empty_cell_is_null_whatever_the_column() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TYPE mood AS ENUM ('ha''ppy', 'b,c'); CREATE TYPE either AS UNION(n INTEGER, \"odd t\" VARCHAR);
         CREATE TABLE t (id INTEGER, \"a \"\"u\"\"\" UNION(n INTEGER, \"odd t\" VARCHAR), e either, m UNION(k mood, t VARCHAR),
            v VARIANT, j JSON, l VARCHAR[], s STRUCT(a INTEGER), kv MAP(VARCHAR, INTEGER), b BLOB, f mood);",
    )
    .await;
    let into = table(Some("main"), "t");
    let columns = columns_of(&file.session, &into).await;
    let empty = |id: &str| std::iter::once(Some(id.to_owned())).chain(vec![None; columns.len() - 1]);
    let mut load = Load {
        table: into,
        create: None,
        key: vec![],
        conflict: Conflict::Stop,
        rows: vec![(2, empty("1").collect()), (3, empty("2").collect())],
        columns: columns.clone(),
    };
    write(&file.session, &load).await.unwrap();
    // One at a time as well, as the first try's refused.
    load.rows = vec![(2, empty("3").collect()), (3, empty("x").collect())];
    assert_eq!(write(&file.session, &load).await.unwrap_err().row, Some(3));
    let null = "SELECT count(*) || ' ' || count(\"a \"\"u\"\"\") + count(e) + count(m) + count(v) + count(j) \
                + count(l) + count(s) + count(kv) + count(b) + count(f) FROM t";
    assert_eq!(file.one(null), "2 0");
    // And what's there is the text it is.
    for (_, row) in &mut load.rows {
        row[0] = Some("4".into());
        (row[1], row[2], row[3]) = (Some("5".into()), Some("it's".into()), Some("ha'ppy".into()));
    }
    write(&file.session, &load).await.unwrap();
    let kept = "SELECT DISTINCT concat_ws(' ', \"a \"\"u\"\"\", e, m, union_tag(\"a \"\"u\"\"\"), union_tag(e), union_tag(m))
                FROM t WHERE id = 4";
    assert_eq!(file.after(kept).await, "5 it's ha'ppy odd t odd t t");
}

/// Hex, or letters with `\xAB` among them, as DuckDB writes them itself; and spaces round what
/// it doesn't read past.
#[tokio::test]
async fn bytes_and_spaces_are_read_as_people_write_them() {
    let file = Open::of(
        "f.duckdb",
        "CREATE TABLE t (id BLOB PRIMARY KEY, yes BOOLEAN, made TIMESTAMP, u UUID, n INTEGER, d DATE, c TIME);",
    )
    .await;
    let into = table(Some("main"), "t");
    let uuid = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
    let ids = ["0xDEADbeef", "abc", "\\xAB\\x00c", "", "0x", "0x61 62"];
    let mut load = Load {
        columns: columns_of(&file.session, &into).await,
        table: into.clone(),
        create: None,
        key: vec!["id".into()],
        conflict: Conflict::Stop,
        rows: (2..)
            .zip(ids)
            .map(|(n, id)| {
                (
                    n,
                    row(&[
                        id,
                        " true",
                        "2026-12-26 10:00:00 ",
                        &format!(" {uuid} "),
                        " 7",
                        " 2026-12-26",
                        " 10:00 ",
                    ]),
                )
            })
            .collect(),
    };
    // `0x` is no bytes, as nothing is.
    assert_eq!(write(&file.session, &load).await.unwrap_err().row, Some(6));
    load.rows.remove(4);
    write(&file.session, &load).await.unwrap();
    let kept = "SELECT string_agg(hex(id), ' ' ORDER BY rowid) || ' ' || \
                count(*) FILTER (yes AND n = 7 AND c = '10:00' AND made = '2026-12-26 10:00:00') FROM t";
    assert_eq!(file.one(kept), "DEADBEEF 616263 AB0063  6162 5");
    // They're found by it, whichever way they're written.
    let key = [Column { takes: Takes::Bytes, ..Column::from("id") }];
    let asked: Vec<Vec<String>> = ["0xdeadbeef", "0x616263", "\\xAB\\x00\\x63", "nobody"]
        .map(|v| vec![D.file_text(Takes::Bytes, v)])
        .into();
    let found = present(&file.session.read_only(), &into, &key, &asked).await.unwrap();
    assert_eq!(found, asked[..3].iter().cloned().collect());
}

/// A new table is numbered from a sequence of its own, under a name that's free; what's added to
/// it later goes on from there.
#[tokio::test]
async fn a_new_table_is_numbered_by_a_sequence_of_its_own() {
    let mut file = Open::of("f.duckdb", "CREATE SCHEMA other; CREATE SEQUENCE other.\"it's_id_seq\"").await;
    for n in 0..3 {
        let sequences = import::sequences(&file.session.read_only()).await.unwrap();
        assert_eq!(sequences.len(), n, "only its own schema's: {sequences:?}");
        let (first, id) = D.identity_column("id", "it's", &sequences);
        let load = Load {
            table: table(None, "it's"),
            create: Some(format!("{};\nCREATE TABLE \"it's\" ({id}, v VARCHAR)", first.unwrap())),
            columns: vec!["v".into()],
            key: vec![],
            conflict: Conflict::Stop,
            rows: (2..1202).map(|i| (i, vec![Some(format!("v{}", i - 1))])).collect(),
        };
        write(&file.session, &load).await.unwrap();
        assert_eq!(
            file.one("SELECT count(*) FROM \"it's\" WHERE v = 'v' || id"),
            "1200",
            "in the file's order"
        );
        // Even with another schema in front.
        file.run("SET schema = 'other'").await.unwrap();
        file.run("INSERT INTO main.\"it's\" (v) VALUES ('later')").await.unwrap();
        file.run("SET schema = 'main'").await.unwrap();
        assert_eq!(file.one("SELECT id FROM \"it's\" WHERE v = 'later'"), "1201");
        // Its sequence stays when it goes, so the next takes another name.
        file.run("DROP TABLE \"it's\"").await.unwrap();
    }
}

/// What's left out of the file is DuckDB's to fill: a default, a sequence, one it works out.
#[tokio::test]
async fn what_the_file_leaves_out_is_filled_in() {
    let file = Open::of(
        "f.duckdb",
        "CREATE SEQUENCE s START 7; CREATE TABLE t (id INTEGER PRIMARY KEY DEFAULT nextval('s'), v VARCHAR,
            twice VARCHAR AS (v || v), made DATE DEFAULT '2026-12-26', note VARCHAR);",
    )
    .await;
    let load = Load {
        table: table(Some("main"), "t"),
        create: None,
        columns: vec!["v".into()],
        key: vec![],
        conflict: Conflict::Stop,
        rows: vec![(2, row(&["a"])), (3, row(&["b"]))],
    };
    write(&file.session, &load).await.unwrap();
    let kept = "SELECT string_agg(concat_ws(' ', id, v, twice, made, note), ', ' ORDER BY id) FROM t";
    assert_eq!(file.after(kept).await, "7 a aa 2026-12-26, 8 b bb 2026-12-26");
}

/// `sales.duckdb` with a schema `sales`, and files named as DuckDB's own databases and schemas
/// are: it goes into the table it's meant for.
#[tokio::test]
async fn it_goes_in_the_table_it_s_meant_for_whatever_the_file_s_called() {
    for (file, schema) in [
        ("sales.duckdb", "sales"),
        ("main.duckdb", "main"),
        ("temp.duckdb", "temp"),
        ("system.duckdb", "main"),
        ("Odd 'One'.db", "Odd 'One'"),
        // A name Windows doesn't allow.
        #[cfg(not(windows))]
        ("Odd \"One\".db", "Odd \"One\""),
    ] {
        let place = Place::new();
        let path = place.at(file);
        let conn = Connection::open(&path).unwrap();
        let catalog: String = conn.query_row("SELECT current_database()", [], |r| r.get(0)).unwrap();
        let of = |schema: &str| format!("{}.{}.plans", D.quote(&catalog), D.quote(schema));
        conn.execute_batch(&format!(
            "CREATE SCHEMA IF NOT EXISTS {0}.{1}; CREATE SCHEMA {0}.other;
             CREATE TABLE {2} (id INTEGER PRIMARY KEY, name VARCHAR, seats INTEGER);
             CREATE TABLE {3} (id INTEGER PRIMARY KEY, name VARCHAR, seats INTEGER);",
            D.quote(&catalog),
            D.quote(schema),
            of(schema),
            of("other")
        ))
        .unwrap_or_else(|e| panic!("{file}: {e}"));
        drop(conn);
        let session = session(&path).await;
        let mut load = plans(&["1 a 1", "2 b 2"]);
        load.table.schema = Some(schema.into());
        write(&session, &load).await.unwrap_or_else(|r| panic!("{file}: {r:?}"));
        load.rows[1].1[0] = Some("x".into());
        assert_eq!(write(&session, &load).await.unwrap_err().row, Some(2), "{file}");
        // And a new one, called as the table of ours is for the one before.
        load.table = table(None, "plans ottosql import");
        load.create =
            Some("CREATE TABLE \"plans ottosql import\" (id VARCHAR, name VARCHAR, seats INTEGER)".into());
        load.key.clear();
        write(&session, &load).await.unwrap_or_else(|r| panic!("{file}: {r:?}"));
        session.close().await;
        let count = |table: String| afresh(&path, &format!("SELECT count(*) FROM {table}"));
        assert_eq!([count(of(schema)), count(of("other"))], ["2", "0"], "{file}");
        assert_eq!(count(format!("{}.main.\"plans ottosql import\"", D.quote(&catalog))), "2", "{file}");
    }
}

/// One an older DuckDB made stays one it can open.
#[tokio::test]
async fn an_older_file_stays_one_after_an_import() {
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
    let session = session(&path).await;
    write(&session, &many(3000)).await.unwrap();
    session.close().await;
    assert_eq!(version(), made);
    assert_eq!(afresh(&path, COUNT), "3003");
}
