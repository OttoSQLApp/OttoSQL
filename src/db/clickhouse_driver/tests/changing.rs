//! Changing the rows of real servers' tables ([`super::real`]), as the grid does (reports/ClickHouse.md,
//! "Editing rows"): that each change is made to the row it was made to in the window and to no other,
//! that what's shown is what's run, and what's said when only some of them are. Each test has a
//! database of its own, which it drops.

use std::time::{Duration, Instant};

use super::super::made::{Made, changed, misfit};
use super::bringing::{LISTS, TYPES, VALUES};
use super::pretend::{Pretend, Reply};
use super::real::{own, servers};
use super::tables::Own;
use super::*;
use crate::db::browse::{self, Column, Fixed, KeyPart, Row, Shape, TableInfo};
use crate::db::dialect::Dialect;
use crate::db::write::{self, Changed, CommitFailure, Pause, Rows, Statement, Together, Toll, Watch};
use crate::import;
use crate::workspace::{ChangeSet, NewCell};

const D: Dialect = Dialect::Clickhouse;

/// A table as a tab has it, and what's staged on it.
pub(super) struct Grid {
    info: TableInfo,
    shape: Shape,
    rows: Vec<Row>,
    pub(super) changes: ChangeSet,
}

impl Grid {
    async fn of(session: &Session, table: browse::TableRef) -> Grid {
        let shape = browse::shape(session, &table, None).await.unwrap_or_else(|f| panic!("{table:?}: {f:?}"));
        let rows = browse::page(session, &table, &shape, 0, 5000, None).await.unwrap();
        let info = TableInfo {
            label: table.name.clone(),
            table,
            estimated_rows: None,
            materialized: false,
            dictionary: false,
            partition_of: None,
        };
        Grid { info, shape, rows, changes: ChangeSet::default() }
    }

    fn column(&self, name: &str) -> usize {
        self.shape.columns.iter().position(|c| c.name == name).unwrap_or_else(|| panic!("{name}"))
    }

    /// The row with `value` in the column `name`, the first there is.
    pub(super) fn find(&self, name: &str, value: &str) -> usize {
        let at = self.column(name);
        self.rows
            .iter()
            .position(|row| row[at].as_deref() == Some(value))
            .unwrap_or_else(|| panic!("{value}"))
    }

    pub(super) fn set(&mut self, row: usize, name: &str, to: Option<&str>) {
        let (at, key) = (self.column(name), self.shape.row_key(D, &self.rows[row]).unwrap());
        let was = self.rows[row][at].as_deref().map(Into::into);
        self.changes.stage(&self.info, &self.shape, key.clone(), at, was, to.map(Into::into));
        self.changes.saw(&self.info.table, &key, Some(row as u64), &self.rows[row]);
    }

    pub(super) fn delete(&mut self, row: usize) {
        let key = self.shape.row_key(D, &self.rows[row]).unwrap();
        let shown =
            self.rows[row][..self.shape.columns.len()].iter().map(|v| v.as_deref().map(str::to_owned));
        self.changes.delete_row(&self.info, &self.shape, key.clone(), shown.collect());
        self.changes.saw(&self.info.table, &key, Some(row as u64), &self.rows[row]);
    }

    pub(super) fn add(&mut self, values: &[(&str, Option<&str>)]) {
        let mut cells = vec![NewCell::Unset; self.shape.columns.len()];
        for (name, value) in values {
            cells[self.column(name)] = NewCell::Set(value.map(Into::into));
        }
        let required = vec![false; cells.len()];
        self.changes.add_row(&self.info, &self.shape, cells, required);
    }

    pub(super) fn statements(&self) -> Vec<Statement> {
        self.changes.statements(D).into_iter().flat_map(|t| t.statements).collect()
    }

    pub(super) async fn commit(&self, session: &Session) -> Result<(), CommitFailure> {
        write::commit(session, &self.statements(), &[]).await
    }

    pub(super) async fn committed(&self, session: &Session) {
        self.commit(session).await.unwrap_or_else(|f| panic!("{:?}: {f:?}", self.statements()));
    }

    /// What the window does when it's told that rows have moved.
    pub(super) fn follow(&mut self, failed: &CommitFailure) {
        let tables = self.changes.statements(D);
        let makes: Vec<_> = tables.iter().flat_map(|t| t.changes.clone()).collect();
        for ((n, row), to) in &failed.moved {
            self.changes.moved(&self.info.table, &makes[*n][*row], to);
        }
        for (n, row) in &failed.rows_landed {
            self.changes.drop_change(&self.info.table, &makes[*n][*row]);
        }
    }
}

impl Own {
    pub(super) async fn grid(&self, name: &str) -> Grid {
        Grid::of(&self.session, self.at(name)).await
    }

    pub(super) async fn all(&mut self, sql: &str) -> Vec<String> {
        rows(&self.run(sql).await).iter().map(|row| row.join(" ")).collect()
    }

    /// The changes the server still has to make to any table here.
    pub(super) async fn pending(&mut self) -> Vec<String> {
        self.all(
            "SELECT command FROM system.mutations WHERE database = currentDatabase() AND NOT is_done AND NOT is_killed",
        )
        .await
    }
}

pub(super) fn said(failed: &CommitFailure) -> &str {
    &failed.failure.message
}

/// Keeps a table's pieces as they came, where the server would put them together. `SYSTEM STOP
/// MERGES` would too, and hold back every change with them.
pub(super) const APART: &str =
    "max_bytes_to_merge_at_max_space_in_pool = 1, max_bytes_to_merge_at_min_space_in_pool = 1";

/// Rows in three pieces that stay apart.
const PIECES: &str =
    "CREATE TABLE t (id UInt32, name String, n Nullable(Int32), price Decimal(9, 2)) ORDER BY id";

async fn in_pieces(db: &mut Own) {
    db.run(&format!("{PIECES} SETTINGS {APART}")).await;
    for from in [0, 10, 20] {
        db.run(&format!(
            "INSERT INTO t SELECT number + {from}, 'name ' || toString(number + {from}), number, 1.5 FROM numbers(10)"
        ))
        .await;
    }
}

const ALL: &str = "SELECT id, name, n, price FROM t ORDER BY id, name";

// ---- Values -----------------------------------------------------------------------

/// Every value that an import keeps, typed in a new row, in a cell of a row alone and in many at
/// once: each is written another way, and all of them are what was typed.
#[tokio::test]
async fn a_value_is_kept_as_it_s_typed_however_it_s_written() {
    let one = async |to: Address, part: usize| {
        let mut db = Own::new(&to, "typed").await;
        for t in TYPES.iter().skip(part).step_by(4) {
            as_typed(&mut db, t, VALUES).await;
        }
        for (t, values) in LISTS.iter().skip(part).step_by(4) {
            as_typed(&mut db, t, values).await;
        }
        db.drop().await;
    };
    let all = servers().into_iter().flat_map(|to| (0..4).map(move |part| (to.clone(), part)));
    futures_util::future::join_all(all.map(|(to, part)| one(to, part))).await;
}

async fn as_typed(db: &mut Own, t: &str, values: &[&str]) {
    let made = Made::of(t);
    let class = import::class(D, t);
    let fits = |v: &&str| misfit("v", t, v).is_none() && import::misfit(D, &class, v).is_none();
    let fits: Vec<&str> = values.iter().copied().filter(fits).collect();
    let lost = changed(db.session.driver(), t, &fits).await.unwrap();
    let mut kept: Vec<&str> =
        fits.iter().enumerate().filter(|(at, _)| !lost.contains(at)).map(|(_, v)| *v).collect();
    // Refused on 26.3: the smallest double ([`a_number_is_kept_to_its_last_digit`]), and a time with
    // its zone in a list, of which a change there makes an empty list and says nothing.
    kept.retain(|v| *v != "5e-324" && !(made.lists() && v.contains("+02:00")));
    let null = if made.lists() || t == "JSON" { t.to_owned() } else { format!("Nullable({t})") };
    db.run(&format!("CREATE TABLE typed (n UInt32, v {t}, w {null}) ORDER BY n")).await;
    let check = async |db: &mut Own, how: &str, kept: &[&str]| {
        let utc = if made.is_moment() { ", 'UTC'" } else { "" };
        let sql = format!(
            "SELECT toString(v), toString(v{utc}), toString(w), toString(w{utc}) FROM typed ORDER BY n"
        );
        let got = db.run(&sql).await;
        let got = rows(&got);
        assert_eq!(got.len(), kept.len(), "{t} {how}");
        for (row, written) in got.iter().zip(kept) {
            for pair in row.chunks(2) {
                assert!(made.same(written, pair[0], pair[1]), "{t} {how}: {written:?} became {pair:?}");
            }
        }
    };
    let mut grid = db.grid("typed").await;
    for (n, value) in kept.iter().enumerate() {
        grid.add(&[("n", Some(&n.to_string())), ("v", Some(value)), ("w", Some(value))]);
    }
    grid.committed(&db.session).await;
    check(db, "in new rows", &kept).await;

    // Each row gets the value of the one after it, all in one statement.
    let mut turned = kept.clone();
    turned.rotate_left(1);
    let mut grid = db.grid("typed").await;
    for (n, value) in turned.iter().enumerate() {
        grid.set(n, "v", Some(value));
        grid.set(n, "w", Some(value));
    }
    if !grid.changes.is_empty() {
        assert_eq!(grid.statements().len(), 1);
        grid.committed(&db.session).await;
        check(db, "together", &turned).await;
    }
    // And one alone, then as NULL.
    let mut alone = turned.clone();
    for value in kept.iter().rev().take(2) {
        let mut grid = db.grid("typed").await;
        grid.set(0, "v", Some(value));
        grid.set(0, "w", Some(value));
        alone[0] = value;
        if grid.changes.is_empty() {
            continue;
        }
        grid.committed(&db.session).await;
        check(db, "alone", &alone).await;
    }
    if null != t {
        let mut grid = db.grid("typed").await;
        for row in 0..grid.rows.len().min(2) {
            grid.set(row, "w", None);
        }
        grid.committed(&db.session).await;
        let nulls = db.all("SELECT countIf(isNull(w)), countIf(isNull(v)) FROM typed").await;
        assert_eq!(nulls, [format!("{} 0", grid.rows.len().min(2))], "{t}");
    }
    db.run("DROP TABLE typed SYNC").await;
}

/// Any double there is comes back to the last bit from a new row, from a change that goes on with
/// none of the settings it was sent with, and from one among many.
#[tokio::test]
async fn a_number_is_kept_to_its_last_digit() {
    // Any bits at all, from the same start each time.
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        f64::from_bits(state)
    };
    let mut any: Vec<f64> = std::iter::from_fn(|| Some(next())).filter(|v| v.is_finite()).take(300).collect();
    any.extend([0.1 + 0.2, 1e22, f64::MAX, f64::MIN_POSITIVE, 39.9]);
    for to in servers() {
        let mut db = Own::new(&to, "digits").await;
        db.run("CREATE TABLE t (n UInt32, v Float64, w Nullable(Float64), l Array(Float64)) ORDER BY n")
            .await;
        let check = async |db: &mut Own, how: &str, of: &[f64]| {
            let got = db
                .all("SELECT reinterpretAsUInt64(v), reinterpretAsUInt64(assumeNotNull(w)) FROM t ORDER BY n")
                .await;
            let want: Vec<String> = of.iter().map(|v| format!("{0} {0}", v.to_bits())).collect();
            assert_eq!(got, want, "{} {how}", to.port);
        };
        let mut grid = db.grid("t").await;
        for (n, v) in any.iter().enumerate() {
            let v = format!("{v:e}");
            grid.add(&[("n", Some(&n.to_string())), ("v", Some(&v)), ("w", Some(&v))]);
        }
        grid.committed(&db.session).await;
        check(&mut db, "new", &any).await;
        any.reverse();
        let mut grid = db.grid("t").await;
        for (n, v) in any.iter().enumerate() {
            grid.set(n, "v", Some(&v.to_string()));
            grid.set(n, "w", Some(&v.to_string()));
        }
        grid.committed(&db.session).await;
        check(&mut db, "together", &any).await;
        for v in [any[7], any[100], any[200]] {
            let mut grid = db.grid("t").await;
            grid.set(0, "v", Some(&format!("{v:e}")));
            grid.set(0, "w", Some(&format!("{v:e}")));
            grid.committed(&db.session).await;
            any[0] = v;
            check(&mut db, "alone", &any).await;
        }
        // The smallest there is, which 26.3 reads as 0: it's kept, or refused.
        let mut grid = db.grid("t").await;
        grid.set(0, "v", Some("5e-324"));
        match grid.commit(&db.session).await {
            Ok(()) => assert_eq!(db.all("SELECT v FROM t WHERE n = 0").await, ["5e-324"]),
            Err(failed) => assert_eq!(said(&failed), "5e-324 can't be read as what v (Float64) holds."),
        }
        db.drop().await;
    }
}

/// ClickHouse makes something else of these and says nothing. Here they're refused before
/// anything's sent, with what it would have made of them.
#[tokio::test]
async fn what_doesn_t_fit_is_refused_before_anything_is_sent() {
    for to in servers() {
        let mut db = Own::new(&to, "misfit").await;
        db.run(
            "CREATE TABLE t (id UInt32, level Int8, day Date, price Decimal(9, 2), at DateTime('UTC'), \
             code FixedString(3), tags Array(Int8), kind Enum8('a' = 1, 'b' = 2)) ORDER BY id",
        )
        .await;
        db.run("INSERT INTO t (id, kind) VALUES (1, 'a'), (2, 'b')").await;
        let before = db.all("SELECT * FROM t ORDER BY id").await;
        for (name, value, says) in [
            ("level", Some("300"), "300 doesn't fit in level (Int8): ClickHouse would store 44."),
            ("level", Some("many"), "many isn't a whole number, which is what level (Int8) holds."),
            ("day", Some("2026-02-31"), "2026-02-31 isn't a date: ClickHouse would store 2026-03-03."),
            (
                "price",
                Some("1.145"),
                "1.145 doesn't fit in price (Decimal(9, 2)): ClickHouse would store 1.14.",
            ),
            ("level", None, "level (Int8) takes no NULL."),
            ("kind", Some("c"), "c can't be read as what kind (Enum8('a' = 1, 'b' = 2)) holds."),
            ("tags", Some("[300]"), "[300] "),
            ("code", Some("abcd"), "abcd "),
            ("at", Some("2026-02-31 10:00:00"), "2026-02-31 10:00:00 "),
        ] {
            for new in [false, true] {
                let mut grid = db.grid("t").await;
                // One that's fine goes with it, and isn't made either.
                grid.set(1, "level", Some("5"));
                if new {
                    grid.add(&[("id", Some("3")), (name, value)]);
                } else {
                    grid.set(0, name, value);
                }
                let failed = grid.commit(&db.session).await.unwrap_err();
                assert!(said(&failed).starts_with(says), "{name}: {}", said(&failed));
                assert!(failed.told && failed.rows_landed.is_empty(), "{failed:?}");
                assert_eq!(failed.sent, Some(0), "{name}");
                assert_eq!(db.all("SELECT * FROM t ORDER BY id").await, before, "{name}");
            }
        }
        db.drop().await;
    }
}

/// A new row is left what it isn't given, each column its own default, beside rows that are given
/// it.
#[tokio::test]
async fn new_rows_go_in_together_with_the_defaults_they_re_left() {
    for to in servers() {
        let mut db = Own::new(&to, "added").await;
        db.run(
            "CREATE TABLE t (id UInt32, name String, note Nullable(String), plan String DEFAULT 'free', \
             twice UInt32 MATERIALIZED id * 2, shout String ALIAS upper(name)) ORDER BY id",
        )
        .await;
        let mut grid = db.grid("t").await;
        grid.add(&[("id", Some("1")), ("name", Some("it's 'one'\n\\two"))]);
        grid.add(&[("id", Some("2")), ("note", Some("")), ("plan", Some("DEFAULT"))]);
        grid.add(&[("id", Some("3")), ("note", None), ("name", Some("NULL"))]);
        grid.add(&[]);
        let [insert] = &grid.statements()[..] else { panic!("one INSERT") };
        let (text, together) = (insert.preview.clone(), insert.together.clone().unwrap());
        assert_eq!(write::insert_lines(&together).join("\n"), text);
        assert_eq!(write::insert_lines(&together).len(), 4);
        grid.committed(&db.session).await;
        let got = db.run("SELECT id, name, note, plan, twice, shout FROM t ORDER BY id").await;
        assert_eq!(
            rows(&got),
            [
                vec!["0", "", "∅", "free", "0", ""],
                vec!["1", "it's 'one'\n\\two", "∅", "free", "2", "IT'S 'ONE'\n\\TWO"],
                vec!["2", "", "", "DEFAULT", "4", ""],
                vec!["3", "NULL", "∅", "free", "6", "NULL"],
            ]
        );
        // One that's all defaults, alone.
        let mut grid = db.grid("t").await;
        grid.add(&[]);
        grid.committed(&db.session).await;
        assert_eq!(db.all("SELECT count() FROM t").await, ["5"]);
        db.drop().await;
    }
}

// ---- Which rows -------------------------------------------------------------------

/// Changes to many rows, and deletes among them, in tables kept in every way there is: each is
/// made to its own row, and the rest stay as they are.
#[tokio::test]
async fn each_change_is_made_to_its_own_row_in_any_kind_of_table() {
    const KINDS: &[&str] = &[
        "ORDER BY id",
        "ORDER BY tuple()",
        "PARTITION BY id % 3 ORDER BY (kind, id)",
        "ORDER BY (kind, id) SETTINGS min_bytes_for_wide_part = 0",
        "ENGINE = ReplacingMergeTree ORDER BY id",
        "ENGINE = SummingMergeTree(n) ORDER BY id",
        // Kept in two orders, where a row's address is another in the second.
        "PROJECTION",
        // Sorted by what isn't said of a row, as its text isn't all there is to it.
        "ORDER BY (at, part, name)",
    ];
    let one = async |to: Address, kind: &str| {
        let mut db = Own::new(&to, "kinds").await;
        let columns = "id UInt32, name String, n Int64, kind LowCardinality(String), at DateTime('Europe/Berlin'), \
                       part Float64, note String";
        let make = match kind {
            "PROJECTION" => {
                format!("CREATE TABLE t ({columns}, PROJECTION by_n (SELECT * ORDER BY name)) ORDER BY id")
            }
            _ => format!("CREATE TABLE t ({columns}) {kind}"),
        };
        let and = if make.contains("SETTINGS") { "," } else { " SETTINGS" };
        let make = format!("{make}{and} {APART}");
        db.run(&make).await;
        for from in [0, 40, 80] {
            db.run(&format!(
                "INSERT INTO t SELECT number + {from}, 'n' || toString(number), number + 1, ['a', 'b'][number % 2 + 1], \
                 toDateTime('2026-10-25 00:00:00', 'UTC') + number * 600, number / 3, 'x' FROM numbers(40)"
            ))
            .await;
        }
        let all = "SELECT id, note FROM t ORDER BY id";
        let mut grid = db.grid("t").await;
        assert_eq!((grid.rows.len(), &grid.shape.read_only), (120, &None), "{kind}");
        let mut want: Vec<Option<String>> = vec![Some("x".to_owned()); 120];
        for id in (0..120).step_by(7) {
            let row = grid.find("id", &id.to_string());
            grid.set(row, "note", Some(&format!("it's {id}")));
            want[id] = Some(format!("it's {id}"));
        }
        for id in (3..120).step_by(29) {
            let row = grid.find("id", &id.to_string());
            grid.delete(row);
            want[id] = None;
        }
        assert_eq!(grid.statements().len(), 1);
        grid.committed(&db.session).await;
        let rows = |want: &[Option<String>]| -> Vec<String> {
            let one = |(id, note): (usize, &Option<String>)| note.as_ref().map(|note| format!("{id} {note}"));
            want.iter().enumerate().filter_map(one).collect()
        };
        assert_eq!(db.all(all).await, rows(&want), "{kind}");
        // One alone, one deleted alone, and the same for several.
        let mut grid = db.grid("t").await;
        grid.set(grid.find("id", "50"), "note", Some("alone"));
        want[50] = Some("alone".to_owned());
        grid.committed(&db.session).await;
        let mut grid = db.grid("t").await;
        grid.delete(grid.find("id", "51"));
        want[51] = None;
        grid.committed(&db.session).await;
        let mut grid = db.grid("t").await;
        for id in [60, 100, 118] {
            grid.set(grid.find("id", &id.to_string()), "note", Some("same"));
            want[id] = Some("same".to_owned());
        }
        assert!(!grid.statements()[0].sql.contains("multiIf"), "{}", grid.statements()[0].sql);
        grid.committed(&db.session).await;
        assert_eq!(db.all(all).await, rows(&want), "{kind}");
        assert!(db.pending().await.is_empty());
        db.drop().await;
    };
    let all = servers().into_iter().flat_map(|to| KINDS.iter().map(move |kind| (to.clone(), *kind)));
    futures_util::future::join_all(all.map(|(to, kind)| one(to, kind))).await;
}

/// Rows that are the same in everything are each a row of their own.
#[tokio::test]
async fn of_rows_that_are_the_same_only_those_picked_change() {
    for to in servers() {
        let mut db = Own::new(&to, "twins").await;
        db.run("CREATE TABLE t (id UInt32, name String) ORDER BY id").await;
        db.run("INSERT INTO t SELECT 1, 'same' FROM numbers(6)").await;
        db.run("INSERT INTO t SELECT 1, 'same' FROM numbers(2)").await;
        let mut grid = db.grid("t").await;
        grid.set(1, "name", Some("second"));
        grid.set(4, "name", Some("fifth"));
        grid.delete(7);
        // Moved together before it's asked for: whichever they are now, it's two of them that
        // change and one that goes.
        db.run("OPTIMIZE TABLE t FINAL").await;
        let failed = grid.commit(&db.session).await.unwrap_err();
        assert_eq!(failed.moved.len(), 3, "{failed:?}");
        grid.follow(&failed);
        grid.committed(&db.session).await;
        let names = db.all("SELECT name, count() FROM t GROUP BY name ORDER BY name").await;
        assert_eq!(names, ["fifth 1", "same 5", "second 1"]);
        db.drop().await;
    }
}

/// What the table is sorted by, split by, and goes by as it puts rows together can't be changed,
/// and says why.
#[tokio::test]
async fn columns_that_can_t_be_changed_are_marked() {
    for to in servers() {
        let mut db = Own::new(&to, "fixed").await;
        let engine = "ENGINE = VersionedCollapsingMergeTree(sign, version)";
        db.run(&format!(
            "CREATE TABLE t (day Date, id UInt32, sign Int8, version UInt8, name String, \
             s AggregateFunction(sum, UInt64)) {engine} PARTITION BY day ORDER BY id"
        ))
        .await;
        let fixed: Vec<_> = db.grid("t").await.shape.columns.iter().map(|c| c.fixed).collect();
        assert_eq!(
            fixed,
            [
                Some(Fixed::Parted),
                Some(Fixed::Sorted),
                Some(Fixed::Cancels),
                // What the server sorts by too, of itself.
                Some(Fixed::Sorted),
                None,
                Some(Fixed::State)
            ]
        );
        for (make, says) in [
            (
                "CREATE TABLE odd (n UInt32) ENGINE = Log",
                "ClickHouse can add rows to a Log table, but not change",
            ),
            ("CREATE TABLE odd (n UInt32) ENGINE = Memory", "The rows of a Memory table have no address"),
        ] {
            db.run(make).await;
            db.run("INSERT INTO odd VALUES (1)").await;
            let mut grid = db.grid("odd").await;
            assert!(
                grid.shape.read_only.as_deref().is_some_and(|why| why.starts_with(says)),
                "{:?}",
                grid.shape
            );
            grid.add(&[("n", Some("2"))]);
            grid.committed(&db.session).await;
            assert_eq!(db.all("SELECT n FROM odd ORDER BY n").await, ["1", "2"]);
            db.run("DROP TABLE odd SYNC").await;
        }
        db.drop().await;
    }
}

// ---- Rows that move ---------------------------------------------------------------

/// The server puts pieces together when it likes, and a row is somewhere else then. What was
/// shown would find nothing or, worse, another row: nothing's sent, and where it is now is told.
#[tokio::test]
async fn a_row_that_was_moved_is_told_of_and_nothing_is_sent() {
    for to in servers() {
        let mut db = Own::new(&to, "moved").await;
        in_pieces(&mut db).await;
        let before = db.all(ALL).await;
        let mut grid = db.grid("t").await;
        grid.set(12, "name", Some("twelve"));
        grid.delete(25);
        grid.add(&[("id", Some("99"))]);
        let shown = grid.statements();
        db.run("OPTIMIZE TABLE t FINAL").await;
        let failed = grid.commit(&db.session).await.unwrap_err();
        assert_eq!(
            (failed.sent, failed.rows_landed.len(), failed.moved.len()),
            (Some(0), 0, 2),
            "{failed:?}"
        );
        assert!(
            said(&failed).starts_with("The server has moved some of these rows, so their SQL is"),
            "{failed:?}"
        );
        assert_eq!(db.all(ALL).await, before);
        grid.follow(&failed);
        let now = grid.statements();
        assert_eq!(shown[0], now[0], "the new row is the same");
        assert_ne!(shown[1].sql, now[1].sql);
        grid.committed(&db.session).await;
        let after = db.all(ALL).await;
        assert_eq!(after.len(), 30);
        assert!(after.contains(&"12 twelve 2 1.5".to_owned()) && !after.iter().any(|r| r.starts_with("25 ")));
        db.drop().await;
    }
}

/// Fifteen commits to a table that's being filled and put together all the while, far more than
/// any is: each change is made once, to its own row, and none is said to be that isn't. Under all
/// that one may never get in on 26.3 (30 s weren't enough, 30 Dec 2026), but it does as soon as
/// there's a pause.
#[tokio::test]
async fn changes_find_their_rows_while_the_server_moves_them() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "busy").await;
        db.run("CREATE TABLE t (id UInt32, name String, times UInt32) ORDER BY id").await;
        for from in 0..4 {
            db.run(&format!("INSERT INTO t SELECT number + {from} * 500, 'x', 0 FROM numbers(500)")).await;
        }
        let other = session(&db.to).await;
        let flag = || std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (done, pause) = (flag(), flag());
        let (over, paused) = (done.clone(), pause.clone());
        let filling = tokio::spawn(async move {
            let mut tab = other.console().await.unwrap();
            let mut n = 10_000;
            while !over.load(std::sync::atomic::Ordering::Relaxed) {
                if paused.load(std::sync::atomic::Ordering::Relaxed) {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    continue;
                }
                run(&mut tab, &format!("INSERT INTO t SELECT number + {n}, 'y', 0 FROM numbers(50)")).await;
                n += 50;
                if n % 2000 == 0 {
                    let _ = query::run(&mut tab, "OPTIMIZE TABLE t FINAL", None).await;
                }
            }
            tab.discard();
            other.close().await;
        });
        let (mut tries, mut pauses) = (0, 0);
        for turn in 0..15 {
            let mut grid = db.grid("t").await;
            for id in [turn, 700 + turn, 1900 - turn] {
                let row = grid.find("id", &id.to_string());
                grid.set(row, "name", Some(&format!("turn {turn}")));
                grid.set(row, "times", Some("1"));
            }
            // The window goes on for 30 s and then says so. Here it's longer, or a Mac busy with
            // other work decides whether the test passes (it did, 30 Dec 2026).
            let since = std::time::Instant::now();
            while since.elapsed() < std::time::Duration::from_secs(90) {
                tries += 1;
                let Err(failed) = grid.commit(&db.session).await else {
                    grid.changes.clear();
                    break;
                };
                assert!(!failed.moved.is_empty() && !failed.in_doubt, "{failed:?}");
                grid.follow(&failed);
                let long = since.elapsed() > std::time::Duration::from_secs(4);
                if long && !pause.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    pauses += 1;
                }
            }
            pause.store(false, std::sync::atomic::Ordering::Relaxed);
            assert!(grid.changes.is_empty(), "turn {turn} never got through");
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        filling.await.unwrap();
        println!("{}: 15 commits took {tries} tries and {pauses} pauses", to.port);
        let changed =
            db.all("SELECT count(), uniqExact(id), sum(times) FROM t WHERE name LIKE 'turn%'").await;
        assert_eq!(changed, ["45 45 45"]);
        let names = db.all("SELECT name, count() FROM t WHERE name LIKE 'turn%' GROUP BY name").await;
        assert!(names.len() == 15 && names.iter().all(|n| n.ends_with(" 3")), "{names:?}");
        assert_eq!(db.all("SELECT count() FROM t WHERE id < 2000").await, ["2000"]);
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// Someone else has changed or deleted it: what's shown isn't there any more, so nothing's done.
#[tokio::test]
async fn a_row_someone_else_changed_stops_the_commit() {
    for to in servers() {
        let mut db = Own::new(&to, "changed").await;
        for theirs in [
            "ALTER TABLE t UPDATE n = 100 WHERE id = 2",
            "DELETE FROM t WHERE id = 2",
            "ALTER TABLE t UPDATE n = NULL WHERE id = 2",
        ] {
            in_pieces(&mut db).await;
            let mut grid = db.grid("t").await;
            grid.set(2, "name", Some("mine"));
            grid.set(15, "name", Some("mine too"));
            grid.add(&[("id", Some("99"))]);
            db.run(&format!("{theirs} SETTINGS mutations_sync = 1")).await;
            let before = db.all(ALL).await;
            let failed = grid.commit(&db.session).await.unwrap_err();
            assert_eq!(
                said(&failed),
                "Nothing was saved: row 3 is no longer as you see it. Reload the table to see what it is now"
            );
            assert_eq!((failed.sent, failed.moved.len()), (Some(0), 0));
            assert_eq!(db.all(ALL).await, before);
            db.run("DROP TABLE t SYNC").await;
        }
        db.drop().await;
    }
}

// ---- What's shown is what's run ---------------------------------------------------

/// Every statement the server has been sent that changes a table is one that was in Preview SQL,
/// to the letter, and each that was there has been sent.
#[tokio::test]
async fn what_s_shown_is_what_is_run() {
    for to in servers() {
        let mut db = Own::new(&to, "shown").await;
        in_pieces(&mut db).await;
        let mut shown = Vec::new();
        let mut keep = |grid: &Grid| {
            for statement in grid.statements() {
                assert_eq!(statement.preview, format!("{};", statement.sql));
                assert!(statement.params.is_empty());
                shown.push(statement.sql);
            }
        };
        let mut grid = db.grid("t").await;
        grid.set(1, "name", Some("it's 'one'"));
        keep(&grid);
        grid.committed(&db.session).await;
        let mut grid = db.grid("t").await;
        grid.set(3, "name", Some("a\nb"));
        grid.set(13, "n", None);
        grid.delete(20);
        grid.add(&[("id", Some("50")), ("name", Some("new"))]);
        grid.add(&[("id", Some("51"))]);
        keep(&grid);
        grid.committed(&db.session).await;
        let mut grid = db.grid("t").await;
        grid.delete(0);
        grid.delete(29);
        keep(&grid);
        grid.committed(&db.session).await;
        // One that's about a row that has moved isn't sent, and the one shown next is.
        let mut grid = db.grid("t").await;
        grid.set(7, "name", Some("seven"));
        db.run("OPTIMIZE TABLE t FINAL").await;
        let failed = grid.commit(&db.session).await.unwrap_err();
        grid.follow(&failed);
        keep(&grid);
        grid.committed(&db.session).await;

        db.run("SYSTEM FLUSH LOGS query_log").await;
        // OPTIMIZE and what the test made itself aside.
        let ran = db
            .run(
                "SELECT query FROM system.query_log WHERE current_database = currentDatabase() \
                 AND type = 'QueryStart' AND is_initial_query AND query_kind IN ('Insert', 'Alter', 'Delete', 'Update') \
                 AND query NOT LIKE 'INSERT INTO t %' ORDER BY event_time_microseconds",
            )
            .await;
        let ran: Vec<&str> = rows(&ran).iter().map(|row| row[0]).collect();
        for (n, (ran, shown)) in ran.iter().zip(&shown).enumerate() {
            // It leaves what an INSERT puts in out of its log.
            let logged = shown.split_once("VALUES").map_or(shown.as_str(), |(start, _)| start);
            let ran = ran.split_once("VALUES").map_or(*ran, |(start, _)| start);
            assert_eq!(ran, logged, "{}: the {n}th", to.port);
        }
        assert_eq!((ran.len(), shown.len()), (5, 5), "{}: {ran:#?}", to.port);
        db.drop().await;
    }
}

// ---- Halfway ----------------------------------------------------------------------

/// A table whose pieces fail where a row's `n` is made 13, which nothing could tell before.
pub(super) const FAILS: &str = "CREATE TABLE t (id UInt32, name String, n Int32, \
                     twice Int32 MATERIALIZED if(n = 13, throwIf(n = 13, 'not 13'), n * 2)) ORDER BY id";

/// The server makes changes a piece of the table at a time. When one can't be made, the rest of
/// them are called off, or it'd be tried for good and hold up every later one, and it's said what
/// was saved. That's no longer staged, and the rest is.
#[tokio::test]
async fn one_that_fails_is_called_off_and_what_was_saved_is_said() {
    for to in servers() {
        let mut db = Own::new(&to, "fails").await;
        db.run(&format!("{FAILS} SETTINGS {APART}")).await;
        for from in [0, 10, 20] {
            db.run(&format!("INSERT INTO t (id, name, n) SELECT number + {from}, 'x', 1 FROM numbers(10)"))
                .await;
        }
        let mut grid = db.grid("t").await;
        grid.add(&[("id", Some("77"))]);
        grid.set(5, "n", Some("2"));
        grid.set(15, "n", Some("13"));
        grid.set(25, "n", Some("3"));
        let failed = grid.commit(&db.session).await.unwrap_err();
        assert!(failed.told && !failed.in_doubt && failed.moved.is_empty(), "{failed:?}");
        assert!(said(&failed).starts_with("The new row") && said(&failed).contains("not 13"), "{failed:?}");
        assert!(db.pending().await.is_empty(), "{:?}", db.pending().await);
        // What's said to be saved is, and nothing else.
        let made = db.all("SELECT id FROM t WHERE n != 1 AND id < 70 ORDER BY id").await;
        assert_eq!(db.all("SELECT count() FROM t WHERE id = 77").await, ["1"]);
        assert_eq!(failed.rows_landed.len(), 1 + made.len(), "{failed:?} {made:?}");
        let words = match made.len() {
            0 => "The new row is saved. The other 3 changes aren't: ".to_owned(),
            n => format!("The new row and {n} of the other 3 changes are saved. "),
        };
        assert!(said(&failed).starts_with(&words), "{made:?}: {}", said(&failed));
        grid.follow(&failed);
        assert_eq!(grid.changes.count(), 3 - made.len());
        // The rest goes in once what's wrong is put right.
        let mut grid = db.grid("t").await;
        grid.set(grid.find("id", "15"), "n", Some("4"));
        grid.committed(&db.session).await;
        db.drop().await;
    }
}

/// A table in pieces of nine rows, `t`, of which a change takes a third of a second for each it
/// goes through. More pieces than the server has hands: 26.3 works on some 12 at once.
pub(super) async fn slow_pieces(db: &mut Own, pieces: u32) {
    db.run("CREATE TABLE t (id UInt32, name String, slow UInt8) PARTITION BY intDiv(id, 10) ORDER BY id")
        .await;
    let rows = pieces * 10;
    db.run(&format!("INSERT INTO t SELECT number, 'x', 0 FROM numbers({rows}) WHERE number % 10 < 9")).await;
    // Only now, or putting them in would take as long, and so would reading them.
    db.run("ALTER TABLE t MODIFY COLUMN slow UInt8 MATERIALIZED sleepEachRow(0.3) + length(name) * 0").await;
}

/// Stop calls the rest off. What's saved by then stays, and is said to be; the rest is still
/// staged. While it goes on it says how far it is, and never less than before. And what's said
/// stays true: on 26.3 a piece that's being changed goes on to its end and is kept, however much
/// it's called off.
#[tokio::test]
async fn a_stop_says_what_was_saved() {
    const PIECES: usize = 20;
    let one = async |to: Address| {
        let mut db = Own::new(&to, "stopped").await;
        slow_pieces(&mut db, PIECES as u32).await;
        let mut grid = db.grid("t").await;
        for piece in 0..PIECES {
            grid.set(grid.find("id", &(piece * 10).to_string()), "name", Some("changed"));
        }
        let (watch, statements) = (Watch::default(), grid.statements());
        let commit = write::commit_watched(&db.session, &statements, &[], &watch);
        let (mut far, mut stopped, mut finishing) = (Vec::new(), None, false);
        let over = std::sync::atomic::AtomicBool::new(false);
        let look = async {
            let began = Instant::now();
            while !watch.can_stop() {
                assert!(began.elapsed() < Duration::from_secs(20), "it never could be stopped");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            for _ in 0..10 {
                far.extend(watch.percent());
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            stopped = Some(Instant::now());
            watch.stop();
            while !over.load(std::sync::atomic::Ordering::SeqCst) {
                finishing |= watch.pause() == Some(Pause::Piece);
                far.extend(watch.percent());
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        let commit = async {
            let done = commit.await;
            over.store(true, std::sync::atomic::Ordering::SeqCst);
            done
        };
        let (done, ()) = tokio::join!(commit, look);
        let (failed, took) = (done.unwrap_err(), stopped.unwrap().elapsed());
        // It's over in seconds, or some more where the server is busy.
        assert!(took < Duration::from_secs(30), "it went on for {took:?}");
        assert!(!far.is_empty() && far.is_sorted(), "{far:?}");
        // What it says meanwhile, and when, is in `what_a_stop_waits_for_is_said_after_a_moment`.
        assert!(watch.pause().is_none(), "it says it still waits");
        println!("{}: {finishing} that it finishes its piece, after {took:?}", to.port);
        assert!(failed.told && !failed.in_doubt, "{failed:?}");
        assert!(db.pending().await.is_empty());
        let landed = failed.rows_landed.len();
        let words = match landed {
            0 => "Stopped. Nothing was saved. The changes are still pending.".to_owned(),
            n => format!(
                "Stopped. {n} of the {PIECES} changes {} saved. The {} still pending.",
                if n == 1 { "is" } else { "are" },
                if n == PIECES - 1 { "last one is".to_owned() } else { format!("other {} are", PIECES - n) }
            ),
        };
        assert_eq!(said(&failed), words);
        assert!(landed < PIECES, "some are never begun");
        // Then, and once each piece would have been done.
        for wait in [0, 3000] {
            tokio::time::sleep(Duration::from_millis(wait)).await;
            let made = db.all("SELECT count() FROM t WHERE name = 'changed'").await;
            assert_eq!(made, [landed.to_string()], "after {wait} ms: {failed:?}");
        }
        println!("{}: {} after {took:?}, at {far:?}", to.port, said(&failed));
        // Stopped before it has begun, nothing's sent.
        let watch = Watch::default();
        watch.stop();
        let failed = write::commit_watched(&db.session, &statements, &[], &watch).await.unwrap_err();
        assert_eq!((failed.sent, failed.rows_landed.len()), (Some(0), 0), "{failed:?}");
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// Until `sql` gives this, or it's been too long.
async fn until(db: &mut Own, sql: &str, wanted: &str) {
    let began = Instant::now();
    while db.all(sql).await != [wanted] {
        assert!(began.elapsed() < Duration::from_secs(30), "never {wanted}: {sql}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Runs `then` once whoever commits can be stopped, or waits for something.
async fn once_it_waits(watch: &Watch, then: impl Future<Output = ()>) {
    let began = Instant::now();
    while !watch.can_stop() {
        assert!(began.elapsed() < Duration::from_secs(30), "it never waited");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    then.await;
}

const BEHIND: &str =
    "An earlier change to t failed and still holds up every later one. It has to be cancelled first: ";

/// Someone's change that failed is tried for good, and every later one to the table waits behind
/// it. That's found out first, with how to call it off: also of one that hadn't failed yet when
/// Commit was pressed.
#[tokio::test]
async fn an_earlier_change_that_s_stuck_is_told_of_first() {
    let one = async |to: Address, meanwhile: bool| {
        let mut db = Own::new(&to, "stuck").await;
        db.run(&format!("{FAILS} SETTINGS {APART}")).await;
        db.run("INSERT INTO t (id, name, n) VALUES (1, 'x', 1), (2, 'x', 1)").await;
        let mut grid = db.grid("t").await;
        grid.set(1, "name", Some("mine"));
        grid.add(&[("id", Some("3"))]);
        db.run("SYSTEM STOP MERGES t").await;
        db.run("ALTER TABLE t UPDATE n = 13 WHERE id = 1 SETTINGS mutations_sync = 0").await;
        let mut other = db.session.console().await.unwrap();
        if !meanwhile {
            run(&mut other, "SYSTEM START MERGES t").await;
            let failed = "SELECT count() FROM system.mutations WHERE database = currentDatabase() AND latest_fail_reason != ''";
            until(&mut db, failed, "1").await;
        }
        let (watch, statements) = (Watch::default(), grid.statements());
        let commit = write::commit_watched(&db.session, &statements, &[], &watch);
        let failed = if meanwhile {
            let goes_on = async {
                assert_eq!(watch.pause(), Some(Pause::Earlier));
                run(&mut other, "SYSTEM START MERGES t").await;
            };
            tokio::join!(commit, once_it_waits(&watch, goes_on)).0
        } else {
            commit.await
        };
        let failed = failed.unwrap_err();
        let kill = said(&failed).strip_prefix(BEHIND).unwrap_or_else(|| panic!("{failed:?}")).to_owned();
        assert!(failed.failure.hint.as_deref().is_some_and(|why| why.contains("not 13")), "{failed:?}");
        assert_eq!((failed.sent, db.all("SELECT count() FROM t").await), (Some(0), vec!["2".to_owned()]));
        assert!(watch.pause().is_none() && !watch.can_stop());
        // As it's given, it does it.
        db.run(&kill).await;
        grid.committed(&db.session).await;
        assert_eq!(db.all("SELECT id, name FROM t ORDER BY id").await, ["1 x", "2 mine", "3 "]);
        other.discard();
        db.drop().await;
    };
    let all = servers().into_iter().flat_map(|to| [(to.clone(), false), (to, true)]);
    futures_util::future::join_all(all.map(|(to, meanwhile)| one(to, meanwhile))).await;
}

/// One that's only slow is waited for, before anything's sent. Stop ends that. What it has done to
/// the rows is seen before ours are changed.
#[tokio::test]
async fn an_earlier_change_that_s_slow_is_waited_for() {
    let one = async |to: Address| {
        let mut db = Own::new(&to, "slow").await;
        in_pieces(&mut db).await;
        let mut grid = db.grid("t").await;
        grid.set(3, "name", Some("mine"));
        grid.add(&[("id", Some("77"))]);
        db.run("SYSTEM STOP MERGES t").await;
        db.run("ALTER TABLE t UPDATE name = 'theirs' WHERE id = 1 SETTINGS mutations_sync = 0").await;
        let (count, statements) = (db.count("t").await, grid.statements());
        let watch = Watch::default();
        let commit = write::commit_watched(&db.session, &statements, &[], &watch);
        let (stopped, ()) = tokio::join!(commit, once_it_waits(&watch, async { watch.stop() }));
        let stopped = stopped.unwrap_err();
        assert_eq!(said(&stopped), "Stopped. Nothing was saved. The changes are still pending.");
        assert_eq!((stopped.sent, db.count("t").await), (Some(0), count));

        let mut other = db.session.console().await.unwrap();
        let watch = Watch::default();
        let commit = write::commit_watched(&db.session, &statements, &[], &watch);
        let (done, ()) = tokio::join!(
            commit,
            once_it_waits(&watch, async {
                assert_eq!(watch.pause(), Some(Pause::Earlier));
                run(&mut other, "SYSTEM START MERGES t").await;
            })
        );
        // Its pieces have other names now, so it's shown again before it runs.
        let failed = done.unwrap_err();
        assert!(failed.rows_landed.is_empty() && failed.moved.len() == 1, "{failed:?}");
        assert_eq!(db.count("t").await, count);
        grid.follow(&failed);
        grid.committed(&db.session).await;
        assert_eq!(db.count("t").await, count + 1);
        assert_eq!(db.count("t WHERE name = 'theirs'").await, 1);
        assert_eq!(db.count("t WHERE name = 'mine'").await, 1);
        other.discard();
        db.drop().await;
    };
    futures_util::future::join_all(servers().into_iter().map(one)).await;
}

/// The server makes changes that wait together in one go, and when one of them fails says so of
/// each. Which it was isn't known then, and isn't guessed. Committing again finds out, and never
/// says of one that's fine that it has to be cancelled.
#[tokio::test]
async fn a_failure_beside_someone_else_s_change_isn_t_said_to_be_ours() {
    let one = async |to: Address, ours_fails: bool| {
        const PIECES: usize = 20;
        let mut db = Own::new(&to, "beside").await;
        db.run("CREATE TABLE t (id UInt32, name String, n Int32, slow UInt8) PARTITION BY intDiv(id, 10) ORDER BY id")
            .await;
        db.run("INSERT INTO t SELECT number, 'x', 1, 0 FROM numbers(200) WHERE number % 10 < 4").await;
        db.run(
            "ALTER TABLE t MODIFY COLUMN slow UInt8 \
             MATERIALIZED sleepEachRow(0.2) + throwIf(n = 13, 'not 13') + length(name) * 0",
        )
        .await;
        let mut grid = db.grid("t").await;
        let first = if ours_fails { "13" } else { "2" };
        for piece in 0..PIECES {
            let row = grid.find("id", &(piece * 10).to_string());
            grid.set(row, "n", Some(if piece == 0 { first } else { "2" }));
        }
        // On our rows too, in another column.
        let theirs = if ours_fails { "name = 'theirs' WHERE id % 10 < 3" } else { "n = 13 WHERE id = 1" };
        db.run("SYSTEM STOP MERGES t").await;
        let mut other = db.session.console().await.unwrap();
        let (watch, statements) = (Watch::default(), grid.statements());
        let comes = once_it_waits(&watch, async {
            run(&mut other, &format!("ALTER TABLE t UPDATE {theirs} SETTINGS mutations_sync = 0")).await;
            run(&mut other, "SYSTEM START MERGES t").await;
        });
        let commit = write::commit_watched(&db.session, &statements, &[], &watch);
        let (failed, ()) = tokio::join!(commit, comes);
        let failed = failed.unwrap_err();
        let why =
            "someone else's change to t was being made at the same time, and one of them failed: not 13";
        assert!(failed.told && !failed.in_doubt && said(&failed).contains(why), "{failed:?}");
        assert!(failed.failure.hint.as_deref().is_some_and(|how| how.contains("Commit again")), "{failed:?}");
        // What's said to be saved is, whatever theirs did to the same rows since.
        let landed = failed.rows_landed.len() as u64;
        assert_eq!(db.count("t WHERE n = 2").await, landed, "{failed:?}");

        grid.follow(&failed);
        let mut again = db.grid("t").await;
        again.set(again.find("id", "3"), "n", Some("4"));
        let began = Instant::now();
        let second = again.commit(&db.session).await;
        println!("{}: ours fails: {ours_fails}, and the next one took {:?}", to.port, began.elapsed());
        if ours_fails {
            // Theirs is fine without ours, and is waited for.
            if let Err(second) = second {
                assert_eq!((second.moved.len(), second.rows_landed.len()), (1, 0), "{second:?}");
                again.follow(&second);
                again.committed(&db.session).await;
            }
            assert_eq!(db.count("t WHERE name = 'theirs'").await, 60);
        } else {
            let second = second.unwrap_err();
            let kill = said(&second).strip_prefix(BEHIND).unwrap_or_else(|| panic!("{second:?}")).to_owned();
            db.run(&kill).await;
            until(&mut db, "SELECT count() FROM system.merges WHERE database = currentDatabase()", "0").await;
            again = db.grid("t").await;
            again.set(again.find("id", "3"), "n", Some("4"));
            again.committed(&db.session).await;
        }
        assert_eq!((db.count("t WHERE n = 4").await, db.count("t WHERE n = 2").await), (1, landed));
        assert!(db.pending().await.is_empty());
        other.discard();
        db.drop().await;
    };
    let all = servers().into_iter().flat_map(|to| [(to.clone(), false), (to, true)]);
    futures_util::future::join_all(all.map(|(to, ours_fails)| one(to, ours_fails))).await;
}

/// A materialized view that can't take a new row in: the row is there all the same, and that's
/// what's said. It isn't staged any more, or it'd go in twice.
#[tokio::test]
async fn a_new_row_a_view_couldn_t_take_is_said_to_be_saved() {
    for to in servers() {
        let mut db = Own::new(&to, "view").await;
        db.run("CREATE TABLE t (n UInt32) ORDER BY n").await;
        db.run("CREATE TABLE sums (n UInt32) ORDER BY n").await;
        db.run("CREATE MATERIALIZED VIEW seen TO sums AS SELECT throwIf(n = 2, 'not two') + n AS n FROM t")
            .await;
        let mut grid = db.grid("t").await;
        grid.add(&[("n", Some("2"))]);
        let failed = grid.commit(&db.session).await.unwrap_err();
        let start = "The new row is saved, but seen couldn't take it in: ";
        assert!(said(&failed).starts_with(start) && said(&failed).contains("not two"), "{failed:?}");
        assert_eq!((failed.rows_landed.len(), db.all("SELECT n FROM t").await), (1, vec!["2".to_owned()]));
        db.drop().await;
    }
}

// ---- Logins -----------------------------------------------------------------------

/// One that may change its tables and not read the server's lists of what it's doing: its changes
/// are made and told all the same, and what it mayn't do is said in the server's words.
#[tokio::test]
async fn a_login_with_few_rights_changes_what_it_may() {
    for to in servers() {
        let mut db = Own::new(&to, "few").await;
        let user = own("few");
        in_pieces(&mut db).await;
        let on = format!("ON {}.*", db.to.database);
        db.run(&format!("CREATE USER {user} IDENTIFIED BY 'x'")).await;
        db.run(&format!("GRANT SELECT, INSERT, ALTER UPDATE, ALTER DELETE {on} TO {user}")).await;
        let theirs = Address { user: user.clone(), password: "x".to_owned(), ..db.to.clone() };
        let theirs = session(&theirs).await;
        let mut tab = theirs.console().await.unwrap();
        let hidden = query::run(&mut tab, "SELECT count() FROM system.mutations", None).await;
        assert!(hidden.is_err(), "it can read them: {hidden:?}");
        tab.discard();

        let mut grid = Grid::of(&theirs, db.at("t")).await;
        grid.set(3, "name", Some("three"));
        grid.set(13, "name", Some("thirteen"));
        grid.add(&[("id", Some("60"))]);
        grid.committed(&theirs).await;
        let mut grid = Grid::of(&theirs, db.at("t")).await;
        grid.delete(grid.find("id", "4"));
        grid.committed(&theirs).await;
        assert_eq!(db.all("SELECT id FROM t WHERE name LIKE 't%' ORDER BY id").await, ["3", "13"]);
        assert_eq!(db.all("SELECT count(), countIf(id = 4) FROM t").await, ["30 0"]);
        // What a change takes is known without those lists too.
        let mut grid = Grid::of(&theirs, db.at("t")).await;
        let key = grid.shape.row_key(D, &grid.rows[0]).unwrap();
        let toll = write::toll(&theirs, &db.at("t"), std::slice::from_ref(&key)).await.unwrap();
        assert_eq!(toll.rows, Some(9), "{toll:?}");
        // Moved, it's told as to anyone.
        grid.set(5, "name", Some("moved"));
        db.run("OPTIMIZE TABLE t FINAL").await;
        let failed = grid.commit(&theirs).await.unwrap_err();
        assert_eq!((failed.moved.len(), failed.sent), (1, Some(0)), "{failed:?}");
        grid.follow(&failed);
        grid.committed(&theirs).await;

        db.run(&format!("REVOKE ALTER UPDATE {on} FROM {user}")).await;
        let mut grid = Grid::of(&theirs, db.at("t")).await;
        grid.add(&[("id", Some("61"))]);
        grid.set(1, "name", Some("no"));
        let failed = grid.commit(&theirs).await.unwrap_err();
        assert!(said(&failed).starts_with("The new row is saved. The other change isn't: "), "{failed:?}");
        assert!(said(&failed).contains("privileges"), "{failed:?}");
        db.run(&format!("REVOKE INSERT {on} FROM {user}")).await;
        let failed = grid.commit(&theirs).await.unwrap_err();
        assert!(said(&failed).starts_with("Nothing was saved: "), "{failed:?}");
        theirs.close().await;
        db.run(&format!("DROP USER {user}")).await;
        db.drop().await;
    }
}

// ---- What it takes ----------------------------------------------------------------

/// The rows the server goes through are those of the pieces that have one that changes.
#[tokio::test]
async fn what_a_commit_takes_is_known_before() {
    for to in servers() {
        let mut db = Own::new(&to, "toll").await;
        db.run(&format!("CREATE TABLE t (id UInt32, name String) ORDER BY id SETTINGS {APART}")).await;
        for (from, count) in [(0, 1000), (1000, 500), (2000, 7)] {
            db.run(&format!("INSERT INTO t SELECT number + {from}, 'x' FROM numbers({count})")).await;
        }
        let grid = db.grid("t").await;
        let key = |id: &str| grid.shape.row_key(D, &grid.rows[grid.find("id", id)]).unwrap();
        let toll = async |db: &Own, ids: &[&str]| {
            let keys: Vec<_> = ids.iter().map(|id| key(id)).collect();
            write::toll(&db.session, &db.at("t"), &keys).await.unwrap()
        };
        assert_eq!(toll(&db, &["2003"]).await, Toll { rows: Some(7), copied_to: vec![] });
        assert_eq!(toll(&db, &["1", "2", "1400"]).await.rows, Some(1500));
        assert_eq!(toll(&db, &[]).await.rows, None);
        db.run("CREATE MATERIALIZED VIEW copied ORDER BY id AS SELECT id FROM t").await;
        assert_eq!(
            toll(&db, &["1", "2003"]).await,
            Toll { rows: Some(1007), copied_to: vec!["copied".into()] }
        );
        // Put together since, it's all of them.
        db.run("OPTIMIZE TABLE t FINAL").await;
        assert_eq!(toll(&db, &["2003"]).await.rows, Some(1507));
        db.drop().await;
    }
}

/// However many they are it's one statement, as the next wouldn't find a piece that this one gave
/// another name.
#[tokio::test]
async fn many_changes_go_in_one() {
    for to in servers() {
        let mut db = Own::new(&to, "lots").await;
        db.run("CREATE TABLE t (id UInt32, name String) ORDER BY id").await;
        db.run("INSERT INTO t SELECT number, 'x' FROM numbers(2000)").await;
        let mut grid = db.grid("t").await;
        for row in 0..1100 {
            grid.set(row, "name", Some(&format!("it is now {row}")));
        }
        for row in 1500..1510 {
            grid.delete(row);
        }
        assert_eq!(grid.statements().len(), 1);
        grid.committed(&db.session).await;
        let right =
            "SELECT countIf(name = 'it is now ' || toString(id)), countIf(name = 'x'), count() FROM t";
        assert_eq!(db.all(right).await, ["1100 890 1990"]);
        db.drop().await;
    }
}

/// A table that has copies, or is told to, leaves out what was put in before to the letter, and
/// says it's done: a row like the last one is a row all the same.
#[tokio::test]
async fn the_same_row_added_twice_is_two_rows() {
    for to in servers() {
        let mut db = Own::new(&to, "again").await;
        db.run("CREATE TABLE t (n UInt32, s String) ORDER BY n SETTINGS non_replicated_deduplication_window = 100")
            .await;
        for there in ["1", "2", "3"] {
            let mut grid = db.grid("t").await;
            grid.add(&[("n", Some("7")), ("s", Some("a"))]);
            grid.committed(&db.session).await;
            assert_eq!(db.all("SELECT count() FROM t").await, [there]);
        }
        db.drop().await;
    }
}

/// ClickHouse Cloud, when a change fails and is called off, gives its number to the pieces that
/// never had it as well (30 Dec 2026). The rows in them say which did, and only those are saved.
#[tokio::test]
async fn a_piece_s_name_isn_t_enough_when_a_change_was_called_off() {
    let table = |types: &str, lines: &[String]| {
        let names = types.split('\t').map(|_| "c").collect::<Vec<_>>().join("\t");
        Reply::table(&[format!("{names}\n{types}\n{}", lines.concat()).as_bytes()])
    };
    let sent = std::sync::Mutex::new(None::<String>);
    let server = Pretend::new(move |asked| {
        let sql = asked.sql.as_str();
        let mut sent = sent.lock().unwrap();
        if sql.starts_with("ALTER TABLE") {
            *sent = Some(sql.replace(['\n', '\t'], " "));
            return Reply::with("", &[], true);
        }
        let texts = |n: usize| vec!["String"; n].join("\t");
        // Piece, place, id and name: the first got its new name, the second didn't, and the third
        // was to be deleted and is.
        let rows = match sent.is_some() {
            false => vec![("all_0_0_0", "1", "one"), ("all_1_1_0", "2", "two"), ("all_2_2_0", "3", "three")],
            true => vec![("all_0_0_0_3", "1", "new"), ("all_1_1_0_3", "2", "two")],
        };
        if sql.contains("AND NOT is_done") {
            table(&if sql.contains("mutation_id !=") { "UInt64".to_owned() } else { texts(4) }, &[])
        } else if sql.starts_with("SELECT count() FROM system.merges") {
            table("UInt64", &["0\n".to_owned()])
        } else if sql.contains("FROM system.merges") {
            table(&texts(2), &[])
        } else if sql.contains("block_numbers.partition_id") {
            let one = |command: &String| format!("0000000000\t{command}\t[\"all\"]\t[\"3\"]\n");
            table(&texts(4), &sent.iter().map(one).collect::<Vec<_>>())
        } else if sql.starts_with("SELECT is_done") {
            table(&texts(5), &["0\t0\tno room\t[\"all_1_1_0\"]\tNOT_ENOUGH_SPACE\n".to_owned()])
        } else if sql.starts_with("SELECT name, rows") {
            table(&texts(2), &["all_0_0_0\t1\nall_1_1_0\t1\nall_2_2_0\t1\n".to_owned()])
        } else if sql.starts_with("SELECT name, active") {
            let one = |n: u8| format!("all_{n}_{n}_0\t0\nall_{n}_{n}_0_3\t1\n");
            table(&texts(2), &[0, 1, 2].map(one))
        } else if sql.contains("_part IN (") {
            let there = rows.iter().filter(|(part, ..)| sql.contains(&format!("('{part}', 0)")));
            let lines = there.map(|(part, id, name)| format!("{part}\t0\t{id}\t{name}\n"));
            table(&texts(4), &lines.collect::<Vec<_>>())
        } else {
            Reply::with("", &[], true)
        }
    })
    .await;
    let session = session(&address(server.port)).await;
    let changed = |piece: u8, id: &str, name: &str, to: Option<&str>| Changed {
        name: format!("row {id}"),
        key: vec![KeyPart::Text(format!("all_{piece}_{piece}_0")), KeyPart::Text("0".to_owned())],
        was: vec![Some(Some(id.to_owned())), Some(Some(name.to_owned()))],
        to: to.map(|to| vec![(1, Some(to.to_owned()))]),
    };
    let column = |name: &str| Column {
        name: name.to_owned(),
        type_name: "String".to_owned(),
        numeric: false,
        binary: false,
        vector: false,
        generated: false,
        not_in_star: false,
        numbered: None,
        fixed: None,
    };
    let statement = write::together(Together {
        table: browse::TableRef { schema: Some("d".to_owned()), name: "t".to_owned(), is_view: false },
        columns: vec![column("id"), column("name")],
        rows: Rows::Old(vec![
            changed(0, "1", "one", Some("new")),
            changed(1, "2", "two", Some("new")),
            changed(2, "3", "three", None),
        ]),
        deletes: true,
    });
    let failed = write::commit(&session, &[statement], &[]).await.unwrap_err();
    assert_eq!(failed.rows_landed, [(0, 0), (0, 2)], "{failed:?}");
    assert!(said(&failed).starts_with("2 of the 3 changes are saved. "), "{failed:?}");
    assert!(server.asked().iter().any(|a| a.sql.starts_with("KILL MUTATION")));
}
