//! Changing real servers' tables themselves ([`super::real`]), as Structure does (reports/ClickHouse.md,
//! "Changing tables"): that what's staged is made, rows and all, before it's said to be; that what
//! can't be is said first; and that a commit that's stopped, or that fails on the rows, leaves
//! nothing half made. Each test has a database of its own, which it drops.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::real::{own, servers};
use super::tables::Own;
use super::*;
use crate::db::alter::clickhouse::{Engine, Keeps, Span};
use crate::db::alter::{self, Alter, ColumnRef, NewCheck, NewColumn, NewIndex, NewTable};
use crate::db::browse::TableInfo;
use crate::db::dialect::Dialect;
use crate::db::structure::{Hold, Structure, structure};
use crate::db::write::{self, CommitFailure, Pause, SchemaRun, Statement, Watch};
use crate::workspace::ChangeSet;

const D: Dialect = Dialect::Clickhouse;

/// What a commit runs, as the window puts it together.
struct Ready {
    edits: Vec<Statement>,
    plans: Vec<(crate::db::browse::TableRef, alter::Plan)>,
    runs: Vec<SchemaRun>,
}

impl Own {
    async fn known(&self, name: &str) -> (TableInfo, Arc<Structure>) {
        let table = self.at(name);
        let s = structure(&self.session, &table).await.unwrap_or_else(|f| panic!("{name}: {f:?}"));
        let info = TableInfo {
            label: name.to_owned(),
            table,
            estimated_rows: None,
            materialized: false,
            dictionary: false,
            partition_of: None,
        };
        (info, Arc::new(s))
    }

    async fn staged(&self, name: &str, edit: impl FnOnce(&mut Alter, &Structure)) -> ChangeSet {
        let (info, s) = self.known(name).await;
        let mut changes = ChangeSet::default();
        changes.edit_alter(&info, &s, true, |a| edit(a, &s));
        changes
    }

    async fn commit(&self, changes: &ChangeSet, watch: &Watch) -> Result<(), CommitFailure> {
        let ready = Ready::of(changes, &self.session);
        write::commit_watched(&self.session, &ready.edits, &ready.runs, watch).await
    }

    /// Changes a table as the app does: what's staged is checked, then made.
    async fn alter(&self, name: &str, edit: impl FnOnce(&mut Alter, &Structure)) {
        let changes = self.staged(name, edit).await;
        assert_eq!(stopped(&changes, &self.session), Vec::<String>::new(), "it isn't let through");
        self.commit(&changes, &Watch::default()).await.unwrap_or_else(|f| panic!("{f:?}"));
    }

    /// What the server says of its own statement for the table, without where it's kept.
    async fn made(&mut self, name: &str) -> String {
        let made = self.run(&format!("SHOW CREATE TABLE {name}")).await;
        let made = rows(&made)[0][0].replace(&format!("{}.", self.to.database), "");
        let made = made.split("\nSETTINGS").next().unwrap_or_default().to_owned();
        made.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// The structure's columns, in words.
    async fn is(&self, name: &str) -> String {
        let (_, s) = self.known(name).await;
        let column = |c: &crate::db::structure::ColumnDef| {
            let default = c.default.as_ref().map(|d| format!(" = {d}")).unwrap_or_default();
            format!("{} {}{default}", c.name, c.type_name)
        };
        s.columns.iter().map(column).collect::<Vec<_>>().join(", ")
    }

    async fn lines(&mut self, sql: &str) -> Vec<String> {
        rows(&self.run(sql).await).iter().map(|row| row.join(" ")).collect()
    }

    async fn unfinished(&mut self) -> Vec<String> {
        self.lines(
            "SELECT command FROM system.mutations \
             WHERE database = currentDatabase() AND NOT is_done AND NOT is_killed",
        )
        .await
    }
}

impl Ready {
    fn of(changes: &ChangeSet, session: &Session) -> Ready {
        let edits = changes.statements(D).into_iter().flat_map(|t| t.statements).collect();
        let schema = changes.schema(D, session.can()).into_iter();
        let plans: Vec<_> = schema.map(|t| (t.table, t.plan.unwrap_or_else(|why| panic!("{why}")))).collect();
        let runs = plans
            .iter()
            .map(|(table, plan)| plan.run(table))
            .chain(changes.actions().iter().map(|a| SchemaRun::of(a.action.statements(D, &a.table))))
            .collect();
        Ready { edits, plans, runs }
    }
}

/// What's said to stop it before Commit.
fn stopped(changes: &ChangeSet, session: &Session) -> Vec<String> {
    let all = changes.schema(D, session.can());
    all.into_iter().flat_map(|t| t.troubles).filter(|t| t.block).map(|t| t.text).collect()
}

fn said(failed: &CommitFailure) -> &str {
    &failed.failure.message
}

fn old(name: &str) -> ColumnRef {
    ColumnRef::Existing(name.into())
}

fn added(a: &mut Alter, name: &str, type_name: &str, default: Option<&str>) -> u64 {
    let id = a.next_id();
    a.added.push(NewColumn {
        id,
        name: name.into(),
        type_name: type_name.into(),
        nullable: false,
        default: default.map(str::to_owned),
        comment: None,
    });
    id
}

fn index(a: &mut Alter, name: &str, column: ColumnRef, method: &str) -> u64 {
    let id = a.next_id();
    a.new_indexes.push(NewIndex {
        id,
        name: name.into(),
        columns: vec![column],
        descending: BTreeSet::new(),
        unique: false,
        method: Some(method.into()),
        condition: None,
        replaces: None,
        key: false,
        drops_first: Vec::new(),
    });
    id
}

fn check(a: &mut Alter, expression: &str) {
    let id = a.next_id();
    a.new_checks.push(NewCheck { id, name: String::new(), expression: expression.into(), replaces: None });
}

/// Pieces of nine rows, one in each partition, each of which takes a while to change `s` in: an
/// index on it is made again, and takes `slow` seconds a row.
async fn slow(db: &mut Own, name: &str, pieces: u32, slow: f32) {
    db.run(&format!(
        "CREATE TABLE {name} (id UInt32, s String, n UInt32) PARTITION BY intDiv(id, 10) ORDER BY id"
    ))
    .await;
    let rows = pieces * 10;
    db.run(&format!(
        "INSERT INTO {name} SELECT number, 'row ' || number, number FROM numbers({rows}) WHERE number % 10 < 9"
    ))
    .await;
    // Only now, or putting them in would take as long.
    db.run(&format!("ALTER TABLE {name} ADD INDEX slowly (length(s) + sleepEachRow({slow})) TYPE minmax"))
        .await;
}

/// Presses Stop `after` it has begun to hear one, and says what was seen of it on the way.
async fn stop_after(
    db: &Own,
    changes: &ChangeSet,
    after: Duration,
) -> (Result<(), CommitFailure>, Vec<u8>, Vec<Pause>) {
    let (watch, over) = (Watch::default(), AtomicBool::new(false));
    let (mut far, mut pauses) = (Vec::new(), Vec::new());
    let look = async {
        let began = Instant::now();
        while !watch.can_stop() {
            assert!(began.elapsed() < Duration::from_secs(20), "it never could be stopped");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let heard = Instant::now();
        while !over.load(Ordering::SeqCst) {
            if heard.elapsed() > after {
                watch.stop();
            }
            far.extend(watch.percent());
            if let Some(pause) = watch.pause().filter(|pause| pauses.last() != Some(pause)) {
                pauses.push(pause);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let commit = async {
        let done = db.commit(changes, &watch).await;
        over.store(true, Ordering::SeqCst);
        done
    };
    let (done, ()) = tokio::join!(commit, look);
    assert!(watch.pause().is_none() && !watch.can_stop(), "it says it's still at something");
    (done, far, pauses)
}

/// Every kind of change at once, which is there with all its rows once Commit is
/// over: the server answers long before.
#[tokio::test]
async fn a_tables_changes_are_made_together_and_over_when_they_re_said_to_be() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "together").await;
        db.run(
            "CREATE TABLE t (id UInt64, country String, note Nullable(String), price Decimal(9, 2) DEFAULT 1, \
             old UInt8, INDEX by_note note TYPE bloom_filter) ORDER BY id",
        )
        .await;
        db.run(
            "INSERT INTO t SELECT number, ['DE', 'IN', 'US'][1 + number % 3], if(number % 2, 'n', NULL), 2, 0 \
             FROM numbers(300000)",
        )
        .await;
        let changes = db
            .staged("t", |a, s| {
                a.retyped.insert("country".into(), "LowCardinality(String)".into());
                a.comments.insert("id".into(), Some("who's it".into()));
                a.defaults.insert("price".into(), Some("0".into()));
                let device = added(a, "the device", "LowCardinality(String)", Some("'web'"));
                a.move_column(s, &ColumnRef::Added(device), 2);
                index(a, "", old("country"), "set(100)");
                check(a, "price >= 0");
                a.dropped_indexes.insert("by_note".into());
            })
            .await;
        assert_eq!(stopped(&changes, &db.session), Vec::<String>::new());
        let ready = Ready::of(&changes, &db.session);
        // The old index goes first, as nothing that's deleted is ever called off.
        assert_eq!(ready.runs[0].statements.len(), 2, "{:?}", ready.runs);
        db.commit(&changes, &Watch::default()).await.unwrap_or_else(|f| panic!("{f:?}"));
        assert!(db.unfinished().await.is_empty(), "it's still at it");
        assert_eq!(
            db.made("t").await,
            "CREATE TABLE t ( `id` UInt64 COMMENT 'who\\'s it', `country` LowCardinality(String), `the device` \
             LowCardinality(String) DEFAULT 'web', `note` Nullable(String), `price` Decimal(9, 2) DEFAULT 0, \
             `old` UInt8, INDEX t_country_idx country TYPE set(100) GRANULARITY 1, CONSTRAINT t_price_check \
             CHECK price >= 0 ) ENGINE = MergeTree ORDER BY id"
        );
        assert_eq!(
            db.lines("SELECT count(), countIf(`the device` = 'web'), uniq(country), sum(price) FROM t").await,
            ["300000 300000 3 600000"]
        );
        let built = "SELECT sum(secondary_indices_uncompressed_bytes) > 0 FROM system.parts \
                     WHERE active AND database = currentDatabase() AND table = 't'";
        assert_eq!(db.lines(built).await, ["1"], "its index isn't built");
        let kept = "SELECT DISTINCT type FROM system.parts_columns WHERE active AND \
                    database = currentDatabase() AND table = 't' AND column = 'country'";
        assert_eq!(db.lines(kept).await, ["LowCardinality(String)"], "its rows aren't rewritten");
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// Renames, two columns that swap names among them, and a delete, beside work that can be called
/// off: they go first, on their own.
#[tokio::test]
async fn a_rename_and_a_delete_go_before_what_can_be_called_off() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "first").await;
        db.run("CREATE TABLE t (id UInt64, a UInt32, b String, c UInt8, d String) ORDER BY id").await;
        db.run("INSERT INTO t SELECT number, number, 'b' || number, 1, 'd' FROM numbers(1000)").await;
        db.alter("t", |a, _| {
            a.renamed.insert("a".into(), "b".into());
            a.renamed.insert("b".into(), "a".into());
            a.dropped.insert("d".into());
            a.retyped.insert("c".into(), "UInt32".into());
        })
        .await;
        assert_eq!(db.is("t").await, "id UInt64, b UInt32, a String, c UInt32");
        assert_eq!(db.lines("SELECT * FROM t WHERE id = 7").await, ["7 7 b7 1"]);
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// NULL given up and allowed, defaults set and taken off, a column moved, an index and a check
/// changed: each alone, one commit after another.
#[tokio::test]
async fn each_change_is_made_alone() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "alone").await;
        db.run("CREATE TABLE t (id UInt64, n Nullable(UInt32), s String DEFAULT 'x', e Enum8('a' = 1)) ORDER BY id")
            .await;
        db.run("INSERT INTO t SELECT number, number, 's', 'a' FROM numbers(100)").await;
        type Step = (&'static str, Box<dyn FnOnce(&mut Alter, &Structure)>, &'static str);
        let steps: Vec<Step> = vec![
            (
                "NOT NULL",
                Box::new(|a, _| {
                    a.nullable.insert("n".into(), false);
                }),
                "id UInt64, n UInt32, s String = 'x', e Enum8('a' = 1)",
            ),
            (
                "NULL allowed again",
                Box::new(|a, _| {
                    a.nullable.insert("n".into(), true);
                }),
                "id UInt64, n Nullable(UInt32), s String = 'x', e Enum8('a' = 1)",
            ),
            (
                "a default taken off",
                Box::new(|a, _| {
                    a.defaults.insert("s".into(), None);
                }),
                "id UInt64, n Nullable(UInt32), s String, e Enum8('a' = 1)",
            ),
            (
                "an Enum with one more",
                Box::new(|a, _| {
                    a.retyped.insert("e".into(), "Enum8('a' = 1, 'b' = 2)".into());
                }),
                "id UInt64, n Nullable(UInt32), s String, e Enum8('a' = 1, 'b' = 2)",
            ),
            (
                "moved to the front",
                Box::new(|a, s| a.move_column(s, &old("e"), 0)),
                "e Enum8('a' = 1, 'b' = 2), id UInt64, n Nullable(UInt32), s String",
            ),
            (
                "another type and no NULL and a default, at once",
                Box::new(|a, _| {
                    a.retyped.insert("n".into(), "Int64".into());
                    a.defaults.insert("n".into(), Some("5".into()));
                }),
                "e Enum8('a' = 1, 'b' = 2), id UInt64, n Int64 = 5, s String",
            ),
        ];
        for (what, edit, is) in steps {
            db.alter("t", edit).await;
            assert_eq!(db.is("t").await, is, "{what}");
            assert!(db.unfinished().await.is_empty(), "{what}");
            assert_eq!(db.lines("SELECT count(), sum(n), uniq(s) FROM t").await, ["100 4950 1"], "{what}");
        }
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// A new table is as it was drawn, and takes rows with a number of their own.
#[tokio::test]
async fn a_table_is_made_as_it_was_drawn() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "drawn").await;
        let mut a = Alter::default();
        let id = added(&mut a, "id", "UInt64", Some(alter::clickhouse::NUMBERS));
        let page = added(&mut a, "page", "LowCardinality(String)", None);
        let seen = added(&mut a, "seen at", "DateTime", None);
        a.create = Some(NewTable {
            keeps: Keeps {
                engine: Engine::Replacing,
                sorted: vec![page, seen],
                split: Some((Span::Month, seen)),
            },
            ..NewTable::default()
        });
        let _ = id;
        let plan = alter::plan(&a, D, db.session.can(), &db.at("page views"), &Structure::default()).unwrap();
        let runs = [plan.run(&db.at("page views"))];
        write::commit(&db.session, &[], &runs).await.unwrap_or_else(|f| panic!("{runs:?}: {f:?}"));
        assert_eq!(
            db.made("`page views`").await,
            "CREATE TABLE `page views` ( `id` UInt64 DEFAULT generateSnowflakeID(), `page` \
             LowCardinality(String), `seen at` DateTime ) ENGINE = ReplacingMergeTree PARTITION BY \
             toYYYYMM(`seen at`) ORDER BY (page, `seen at`)"
        );
        db.run("INSERT INTO `page views` (page, `seen at`) VALUES ('a', now()), ('b', now())").await;
        assert_eq!(db.lines("SELECT count(), uniq(id), min(id) > 0 FROM `page views`").await, ["2 2 1"]);
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// Stop undoes what isn't done: the column is what it was in every piece, those that were changed
/// by then too, and what was made beside it stays. It says all of that, and what it ran for it.
#[tokio::test]
async fn a_stop_puts_a_half_changed_column_back() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "halfway").await;
        slow(&mut db, "t", 16, 0.05).await;
        let before = db.lines("SELECT * FROM t ORDER BY id").await;
        let changes = db
            .staged("t", |a, _| {
                a.retyped.insert("s".into(), "LowCardinality(String)".into());
                a.comments.insert("n".into(), Some("a number".into()));
                index(a, "by_n", old("n"), "minmax");
            })
            .await;
        let (done, far, pauses) = stop_after(&db, &changes, Duration::from_millis(700)).await;
        let failed = done.unwrap_err();
        assert!(far.is_sorted(), "{far:?}");
        assert!(pauses.ends_with(&[Pause::Back]), "{pauses:?}");
        assert_eq!(
            said(&failed),
            "Stopped. s is String again, and the index by_n isn't there; both are still pending. The other \
             change is saved."
        );
        assert!(failed.told && !failed.in_doubt && failed.edits_landed, "{failed:?}");
        assert_eq!(
            (failed.schema_landed.as_slice(), failed.schema.as_ref().unwrap().undone.len()),
            (&[1][..], 2),
            "{failed:?}"
        );
        let sent = failed.schema.as_ref().unwrap().sent.clone();
        assert!(sent.len() == 3 && sent[1].ends_with("DROP INDEX `by_n`"), "{sent:?}");
        assert!(sent[2].ends_with("MODIFY COLUMN `s` String"), "{sent:?}");
        assert!(db.unfinished().await.is_empty());
        assert_eq!(db.is("t").await, "id UInt32, s String, n UInt32");
        assert!(db.made("t").await.contains("`n` UInt32 COMMENT 'a number'"));
        assert!(!db.made("t").await.contains("by_n"));
        let kept = "SELECT DISTINCT type FROM system.parts_columns WHERE active AND \
                    database = currentDatabase() AND table = 't' AND column = 's'";
        assert_eq!(db.lines(kept).await, ["String"], "some of its pieces are still the other way");
        assert_eq!(db.lines("SELECT * FROM t ORDER BY id").await, before);

        // What's left is what's still pending, and goes through as it is.
        let (_, s) = db.known("t").await;
        let mut left = changes.clone();
        let ready = Ready::of(&changes, &db.session);
        let (table, plan) = &ready.plans[0];
        left.landed(table, &plan.steps, &failed.undone_in(0), Some(s));
        assert_eq!(left.count(), 2);
        db.run("ALTER TABLE t DROP INDEX slowly").await;
        db.commit(&left, &Watch::default()).await.unwrap_or_else(|f| panic!("{f:?}"));
        assert_eq!(db.is("t").await, "id UInt32, s LowCardinality(String), n UInt32");
        assert!(db.made("t").await.contains("INDEX by_n n TYPE minmax"));
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// A value that isn't one of the new type fails the change on the rows, once the table has it
/// already. The column is what it was again, and nothing holds up the next change.
#[tokio::test]
async fn a_change_that_fails_on_the_rows_is_undone() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "failing").await;
        db.run("CREATE TABLE t (id UInt64, s String, n UInt8 DEFAULT 3) PARTITION BY id % 4 ORDER BY id")
            .await;
        db.run("INSERT INTO t (id, s) SELECT number, if(number = 777, 'none', toString(number)) FROM numbers(1000)")
            .await;
        let changes = db
            .staged("t", |a, _| {
                a.retyped.insert("s".into(), "UInt32".into());
                a.defaults.insert("s".into(), Some("1".into()));
                a.comments.insert("n".into(), Some("three".into()));
            })
            .await;
        let failed = db.commit(&changes, &Watch::default()).await.unwrap_err();
        let told = said(&failed);
        assert!(told.contains("'none'") && told.contains("s is String again; both its changes"), "{told}");
        assert!(told.ends_with("The other change is saved."), "{told}");
        assert!(db.unfinished().await.is_empty(), "it's tried again and again");
        assert_eq!(db.is("t").await, "id UInt64, s String, n UInt8 = 3");
        assert_eq!(db.lines("SELECT count(), countIf(s = 'none') FROM t").await, ["1000 1"]);
        db.alter("t", |a, _| {
            a.retyped.insert("n".into(), "UInt16".into());
        })
        .await;
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// Someone else's change that comes while ours is being made is theirs: ours is called off, when it
/// fails or it's stopped, and theirs goes through all the rows.
#[tokio::test]
async fn someone_else_s_change_is_left_alone() {
    let one = async |to: Address, stops: bool| {
        let mut db = Own::new(&to, "theirs").await;
        db.run("CREATE TABLE t (id UInt32, s String, n UInt32) PARTITION BY intDiv(id, 10) ORDER BY id")
            .await;
        db.run("INSERT INTO t SELECT number, if(number = 5, 'none', toString(number)), 1 FROM numbers(40)")
            .await;
        let changes = db
            .staged("t", |a, _| {
                a.retyped.insert("s".into(), "UInt32".into());
                index(a, "by_n", old("n"), "minmax");
            })
            .await;
        db.run("SYSTEM STOP MERGES t").await;
        let mut other = db.session.console().await.unwrap();
        let watch = Watch::default();
        let comes = async {
            let began = Instant::now();
            while !watch.can_stop() {
                assert!(began.elapsed() < Duration::from_secs(30), "it never could be stopped");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            run(&mut other, "ALTER TABLE t UPDATE n = 2 WHERE 1 SETTINGS mutations_sync = 0").await;
            if stops {
                watch.stop();
                // Not what puts ours back either, which waits behind theirs.
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            run(&mut other, "SYSTEM START MERGES t").await;
        };
        let (failed, ()) = tokio::join!(db.commit(&changes, &watch), comes);
        let failed = failed.unwrap_err();
        let told = said(&failed);
        if stops {
            assert!(told.starts_with("Stopped. "), "{told}");
        } else {
            let why = "Someone else's change to t was being made at the same time, and one of them failed: ";
            assert!(told.starts_with(why) && told.contains("'none'"), "{told}");
        }
        // Theirs can't go through while the column is half changed, and what puts ours back is
        // behind it: neither holds up the other.
        assert!(told.contains("s is String again, and the index by_n isn't there"), "{told}");
        assert!(!failed.failure.hint.as_deref().unwrap_or("").contains("holds up"), "{failed:?}");
        assert!(!db.made("t").await.contains("by_n"));
        assert_eq!(db.is("t").await, "id UInt32, s String, n UInt32");
        let began = Instant::now();
        while !db.unfinished().await.is_empty() {
            assert!(began.elapsed() < Duration::from_secs(30), "{:?}", db.unfinished().await);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(db.lines("SELECT n, count() FROM t GROUP BY n").await, ["2 40"], "theirs is half made");
        other.discard();
        db.drop().await;
    };
    let all = servers().into_iter().flat_map(|to| [(to.clone(), false), (to, true)]);
    futures_util::future::join_all(all.map(|(to, stops)| one(to, stops))).await;
}

/// What the server is still at for a statement is known by the names in it, however they're
/// written: none is said to be over before it is, nor to be put back.
#[tokio::test]
async fn a_change_with_an_odd_name_is_followed_too() {
    const NAMES: [&str; 5] = ["we`ird", "a\\b", "say \"n\", it's", "é (x)", "select"];
    let one = async |to: Address, n: usize| {
        let name = NAMES[n];
        let mut db = Own::new(&to, "odd").await;
        let quote = |name: &str| format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"));
        let (quoted, index_quoted) = (quote(name), quote(&format!("{name} i")));
        db.run(&format!("CREATE TABLE t (id UInt32, {quoted} String) ORDER BY id")).await;
        db.run("INSERT INTO t SELECT number, 'x' FROM numbers(10)").await;
        let changes = db
            .staged("t", |a, _| {
                a.retyped.insert(name.into(), "LowCardinality(String)".into());
                index(a, &format!("{name} i"), old("id"), "minmax");
            })
            .await;
        let mut other = db.session.console().await.unwrap();
        for stops in [true, false] {
            db.run("SYSTEM STOP MERGES t").await;
            let (watch, over) = (Watch::default(), AtomicBool::new(false));
            let commit = async {
                let done = db.commit(&changes, &watch).await;
                over.store(true, Ordering::SeqCst);
                done
            };
            let goes_on = async {
                let began = Instant::now();
                while !watch.can_stop() {
                    assert!(began.elapsed() < Duration::from_secs(30), "it isn't followed: {name}");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                if stops {
                    watch.stop();
                    // Until what undoes it is asked for, however long that takes: let go before, the
                    // change could be made before it's called off.
                    let back = "SELECT count() FROM system.mutations \
                         WHERE database = currentDatabase() AND NOT is_done AND NOT is_killed \
                         AND command NOT LIKE '%LowCardinality%' AND command NOT LIKE '%MATERIALIZE%'";
                    while rows(&run(&mut other, back).await)[0][0] == "0" {
                        assert!(began.elapsed() < Duration::from_secs(60), "it isn't undone: {name}");
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(!over.load(Ordering::SeqCst), "it was said to be over: {name}, {stops}");
                run(&mut other, "SYSTEM START MERGES t").await;
            };
            let (done, ()) = tokio::join!(commit, goes_on);
            assert!(db.unfinished().await.is_empty(), "{name}: {:?}", db.unfinished().await);
            match stops {
                true => {
                    let failed = done.unwrap_err();
                    let told = said(&failed);
                    assert!(told.contains(&format!("{name} is String again")), "{told}");
                    assert_eq!(db.is("t").await, format!("id UInt32, {name} String"));
                    // The server lists the column first and the index a moment later: stopped in
                    // between, the index is made, and said to be.
                    let there = db.made("t").await.contains(" INDEX ");
                    assert_eq!(told.contains("The other change is saved."), there, "{told}");
                    assert_eq!(told.contains("and the index"), !there, "{told}");
                    if there {
                        db.run(&format!("ALTER TABLE t DROP INDEX {index_quoted}")).await;
                        assert!(db.unfinished().await.is_empty(), "{:?}", db.unfinished().await);
                    }
                }
                false => {
                    done.unwrap_or_else(|f| panic!("{name}: {f:?}"));
                    assert_eq!(db.is("t").await, format!("id UInt32, {name} LowCardinality(String)"));
                }
            }
        }
        other.discard();
        db.drop().await;
    };
    let all = servers().into_iter().flat_map(|to| (0..NAMES.len()).map(move |n| (to.clone(), n)));
    futures_util::future::join_all(all.map(|(to, n)| one(to, n))).await;
}

/// One table's changes stay when the next one's are refused, and what's said counts them all.
#[tokio::test]
async fn what_was_made_before_one_that_is_refused_stays() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "refused").await;
        for name in ["a", "b"] {
            db.run(&format!("CREATE TABLE {name} (id UInt64, s String) ORDER BY id")).await;
        }
        let mut changes = db
            .staged("a", |a, _| {
                a.comments.insert("s".into(), Some("words".into()));
            })
            .await;
        let (info, s) = db.known("b").await;
        changes.edit_alter(&info, &s, true, |a| {
            added(a, "c", "NoSuchType", None);
        });
        let failed = db.commit(&changes, &Watch::default()).await.unwrap_err();
        let told = said(&failed);
        assert!(told.starts_with("1 of the 2 changes is saved. The other change isn't: "), "{told}");
        assert!(told.contains("NoSuchType"), "{told}");
        assert_eq!(failed.schema_landed, [1, 0]);
        assert!(db.made("a").await.contains("COMMENT 'words'"));
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// A change of someone's that's stuck is told of before anything's sent, and one that's still
/// being made is waited for, which Stop ends.
#[tokio::test]
async fn anothers_change_is_waited_for_or_told_of() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "behind").await;
        db.run("CREATE TABLE t (id UInt64, s String) ORDER BY id").await;
        db.run("INSERT INTO t VALUES (1, 'x')").await;
        db.run("SYSTEM STOP MERGES t").await;
        let background = "SETTINGS mutations_sync = 0, alter_sync = 0";
        db.run(&format!("ALTER TABLE t UPDATE s = 'y' WHERE id = 1 {background}")).await;
        let changes = db
            .staged("t", |a, _| {
                a.comments.insert("s".into(), Some("words".into()));
            })
            .await;
        let (done, _, pauses) = stop_after(&db, &changes, Duration::from_millis(300)).await;
        let failed = done.unwrap_err();
        assert_eq!(said(&failed), "Stopped. Nothing was saved. The change is still pending.");
        assert_eq!((pauses.as_slice(), failed.schema_landed.as_slice()), (&[Pause::Earlier][..], &[0][..]));
        assert_eq!(failed.schema.as_ref().unwrap().sent, [""; 0]);
        assert!(!db.made("t").await.contains("COMMENT"));

        let going = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mut tab = db.session.console().await.unwrap();
            run(&mut tab, "SYSTEM START MERGES t").await;
            tab.discard();
        };
        let watch = Watch::default();
        let (done, ()) = tokio::join!(db.commit(&changes, &watch), going);
        done.unwrap_or_else(|f| panic!("{f:?}"));
        assert!(db.made("t").await.contains("COMMENT 'words'"));

        db.run(&format!("ALTER TABLE t UPDATE s = toString(throwIf(1)) WHERE id = 1 {background}")).await;
        let began = Instant::now();
        while db.lines("SELECT count() FROM system.mutations WHERE database = currentDatabase() AND latest_fail_reason != '' AND NOT is_done").await != ["1"] {
            assert!(began.elapsed() < Duration::from_secs(20), "it never failed");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let failed = db.commit(&changes, &Watch::default()).await.unwrap_err();
        assert!(
            said(&failed).contains("holds up every later one") && said(&failed).contains("KILL MUTATION")
        );
        assert!(!failed.edits_landed && failed.schema_landed.is_empty(), "{failed:?}");
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// What keeps a table as it is, is known before anything is staged on it: the columns it's kept
/// by, each with how; what reads it, and what fills it; and how long it can be brought back for.
#[tokio::test]
async fn what_a_table_is_held_by_is_known() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "held").await;
        db.run("CREATE TABLE raw (id UInt64, body String, extra String) ORDER BY id").await;
        db.run(
            "CREATE TABLE t (id UInt64, d Date, v UInt32, gone DateTime, old DateTime, b String, \
             note String TTL old + toIntervalDay(1), free String, INDEX i free TYPE minmax, \
             CONSTRAINT c CHECK free != 'x', PROJECTION p (SELECT b, count() GROUP BY b)) \
             ENGINE = ReplacingMergeTree(v) PARTITION BY toYYYYMM(d) ORDER BY (id, intHash32(id)) \
             SAMPLE BY intHash32(id) TTL gone + toIntervalYear(1) \
             SETTINGS deduplicate_merge_projection_mode = 'drop'",
        )
        .await;
        db.run("CREATE MATERIALIZED VIEW `f'ill` TO t AS SELECT id, body AS b FROM raw").await;
        db.run("CREATE TABLE names (id UInt64, name String) ORDER BY id").await;
        let source = format!("CLICKHOUSE(TABLE 'names' DB '{}' USER 'root')", db.to.database);
        db.run(&format!(
            "CREATE DICTIONARY dict (id UInt64, name String) PRIMARY KEY id SOURCE({source}) LAYOUT(FLAT()) \
             LIFETIME(0)"
        ))
        .await;
        db.run("CREATE TABLE plain (id UInt64) ENGINE = Memory").await;

        let (_, s) = db.known("t").await;
        let storage = s.storage.as_ref().unwrap();
        let held: Vec<(&str, Hold)> =
            storage.held.iter().map(|(i, by)| (s.columns[*i].name.as_str(), by.clone())).collect();
        assert_eq!(
            held,
            [
                ("id", Hold::Sorted),
                ("id", Hold::Sampled),
                ("d", Hold::Split),
                ("v", Hold::Engine),
                ("gone", Hold::Ttl),
                ("old", Hold::Ttl),
                ("b", Hold::Projection("p".to_owned())),
            ]
        );
        let database = &db.to.database;
        let filled: Vec<(&str, &str, String)> = storage
            .filled_by
            .iter()
            .map(|f| (f.name.as_str(), f.label.as_str(), f.columns.join(" ")))
            .collect();
        assert_eq!(filled, [(&*format!("`{database}`.`f'ill`"), "f'ill", "id b".to_owned())]);
        assert!(storage.facts.contains(&("Filled by", "f'ill".to_owned())), "{:?}", storage.facts);
        assert_eq!((storage.undrop, storage.needed_by.len()), (Some(480), 0));

        // The one it reads: which of its columns, and where they go.
        let (_, raw) = db.known("raw").await;
        let [view] = &raw.views[..] else { panic!("{:?}", raw.views) };
        assert_eq!((view.materialized, view.into.as_deref()), (true, Some("t")));
        assert_eq!(view.uses, ["id", "body"]);
        assert!(raw.storage.as_ref().unwrap().filled_by.is_empty());

        let of = async |name: &str| {
            let (_, s) = db.known(name).await;
            let storage = s.storage.clone().unwrap();
            (storage.needed_by, storage.undrop)
        };
        assert_eq!(of("names").await, (vec!["dict".to_owned()], Some(480)));
        assert_eq!(of("plain").await, (Vec::new(), None));
        db.run("DROP DICTIONARY dict").await;
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// A login that sees none of the server's lists changes what it may, and waits for it.
#[tokio::test]
async fn a_login_with_few_rights_changes_its_tables() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "few").await;
        let user = own("few");
        db.run("CREATE TABLE t (id UInt64, s String) ORDER BY id").await;
        db.run("INSERT INTO t SELECT number, toString(number) FROM numbers(100000)").await;
        let on = format!("ON {}.*", db.to.database);
        db.run(&format!("CREATE USER {user} IDENTIFIED BY 'x'")).await;
        db.run(&format!("GRANT SELECT, INSERT, ALTER, SHOW {on} TO {user}")).await;
        let theirs = Address { user: user.clone(), password: "x".to_owned(), ..db.to.clone() };
        let theirs = session(&theirs).await;
        let changes = db
            .staged("t", |a, _| {
                a.retyped.insert("s".into(), "UInt32".into());
                index(a, "by_s", old("s"), "minmax");
            })
            .await;
        let ready = Ready::of(&changes, &theirs);
        write::commit(&theirs, &[], &ready.runs).await.unwrap_or_else(|f| panic!("{f:?}"));
        assert!(db.unfinished().await.is_empty(), "it didn't wait");
        assert_eq!(db.is("t").await, "id UInt64, s UInt32");
        theirs.close().await;
        db.run(&format!("DROP USER {user}")).await;
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}
