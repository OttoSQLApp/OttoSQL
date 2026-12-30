//! What's told of a server's tables, on real ones ([`super::real`]). Each test has a database
//! of its own, which it drops.

use std::collections::BTreeSet;

use super::real::{own, servers};
use super::*;
use crate::db::browse::{self, Shape, TableInfo, TableRef};
use crate::db::can::Can;
use crate::db::clause::RowsView;
use crate::db::stop::Stop;
use crate::db::structure::{self, IndexKind, Item, Structure};
use crate::db::{check, export, routines, values};
use crate::workspace::filters::{FilterColumn, value_conditions};

/// A database of a test's own, with a session on it and a query tab.
pub(super) struct Own {
    pub(super) to: Address,
    pub(super) session: Session,
    pub(super) tab: Console,
    /// Whether it's in ClickHouse Cloud, or somewhere like it.
    cloud: bool,
}

impl Own {
    pub(super) async fn new(to: &Address, name: &str) -> Own {
        let database = own(name);
        let mut root = session(to).await.console().await.unwrap();
        run(&mut root, &format!("CREATE DATABASE {database}")).await;
        let to = Address { database, ..to.clone() };
        let session = session(&to).await;
        let mut tab = session.console().await.unwrap();
        let kind = "SELECT engine FROM system.databases WHERE name = currentDatabase()";
        let cloud = rows(&run(&mut tab, kind).await)[0][0] == "Shared";
        Own { to, session, tab, cloud }
    }

    pub(super) async fn run(&mut self, sql: &str) -> Outcome {
        run(&mut self.tab, sql).await
    }

    async fn listed(&self) -> Vec<TableInfo> {
        browse::tables(&self.session).await.unwrap()
    }

    pub(super) fn at(&self, name: &str) -> TableRef {
        TableRef { schema: Some(self.to.database.clone()), name: name.to_owned(), is_view: false }
    }

    async fn shape(&self, name: &str) -> Shape {
        browse::shape(&self.session, &self.at(name), None).await.unwrap_or_else(|f| panic!("{name}: {f:?}"))
    }

    pub(super) async fn structure(&self, name: &str) -> Structure {
        structure::structure(&self.session, &self.at(name)).await.unwrap_or_else(|f| panic!("{name}: {f:?}"))
    }

    /// Every row, as the pages of `limit` give them.
    async fn pages(&self, name: &str, limit: u64) -> Vec<Vec<String>> {
        let shape = self.shape(name).await;
        let mut read = Vec::new();
        for page in 0.. {
            let rows = browse::page(&self.session, &self.at(name), &shape, page * limit, limit, None).await;
            let rows = rows.unwrap_or_else(|f| panic!("{name}: {f:?}"));
            let last = rows.is_empty();
            let width = shape.columns.len();
            read.extend(rows.into_iter().map(|row| {
                row[..width].iter().map(|v| v.as_deref().unwrap_or("∅").to_owned()).collect::<Vec<_>>()
            }));
            if last {
                break;
            }
        }
        read
    }

    pub(super) async fn drop(mut self) {
        let database = self.to.database.clone();
        // ClickHouse Cloud can take minutes to be done with it.
        let sync = if self.cloud { "" } else { " SYNC" };
        self.run(&format!("DROP DATABASE {database}{sync}")).await;
        self.tab.discard();
        self.session.close().await;
    }
}

fn names(shape: &Shape) -> Vec<&str> {
    shape.columns.iter().map(|c| c.name.as_str()).collect()
}

/// One of each kind, for the tests that go through them all: what makes it, and whether its rows
/// have an address of their own.
const KINDS: &[(&str, &str, bool)] = &[
    ("plain", "CREATE TABLE plain (n UInt32, s String) ORDER BY n", true),
    ("no_order", "CREATE TABLE no_order (n UInt32, s String) ORDER BY tuple()", true),
    ("replacing", "CREATE TABLE replacing (n UInt32, s String) ENGINE = ReplacingMergeTree ORDER BY n", true),
    ("split", "CREATE TABLE split (n UInt32, s String) PARTITION BY n % 5 ORDER BY (s, n)", true),
    (
        "falling",
        "CREATE TABLE falling (n UInt32, s String) ORDER BY (s DESC, n) \
         SETTINGS allow_experimental_reverse_key = 1",
        true,
    ),
    ("memory", "CREATE TABLE memory (n UInt32, s String) ENGINE = Memory", false),
    ("logged", "CREATE TABLE logged (n UInt32, s String) ENGINE = Log", false),
    (
        "over_all",
        "CREATE TABLE over_all (n UInt32, s String) ENGINE = Merge(currentDatabase(), '^plain$')",
        false,
    ),
    (
        "spread",
        "CREATE TABLE spread (n UInt32, s String) ENGINE = Distributed('default', currentDatabase(), 'plain')",
        false,
    ),
    ("seen", "CREATE VIEW seen AS SELECT n, s FROM plain", false),
    ("kept", "CREATE MATERIALIZED VIEW kept ORDER BY n AS SELECT n, s FROM plain", true),
    ("kept_there", "CREATE MATERIALIZED VIEW kept_there TO no_order AS SELECT n, s FROM memory", true),
];

/// Each of [`KINDS`], those that are filled themselves with 3,000 rows in several pieces, many of
/// them with the same `s`.
async fn one_of_each(db: &mut Own) {
    for (_, make, _) in KINDS {
        db.run(make).await;
    }
    // Pieces of a table stay apart, so that the pages have more than one to go through.
    for name in ["plain", "no_order", "replacing", "split", "falling"] {
        db.run(&format!("SYSTEM STOP MERGES {name}")).await;
    }
    for name in ["plain", "replacing", "split", "falling", "memory", "logged"] {
        for from in [2000, 0, 1000] {
            db.run(&format!(
                "INSERT INTO {name} SELECT number + {from}, 's' || toString(number % 7) FROM numbers(1000)"
            ))
            .await;
        }
    }
}

#[tokio::test]
async fn each_kind_of_table_is_listed_as_what_it_is() {
    for to in servers() {
        let mut db = Own::new(&to, "listed").await;
        one_of_each(&mut db).await;
        db.run(
            "CREATE DICTIONARY words (n UInt64, s String) PRIMARY KEY n \
             SOURCE(CLICKHOUSE(TABLE 'plain' DB currentDatabase())) LAYOUT(FLAT()) LIFETIME(0)",
        )
        .await;
        db.run("CREATE TABLE `it's \"odd\" \\`one\\` \\\\ ü` (n UInt8) ORDER BY n").await;
        // This tab's alone, so not in the list.
        db.run("CREATE TEMPORARY TABLE only_here (n UInt8)").await;

        let listed = db.listed().await;
        let is = |name: &str| {
            let one = listed.iter().find(|t| t.table.name == name);
            let one = one.unwrap_or_else(|| panic!("{name} isn't in {listed:#?}"));
            (one.table.is_view, one.materialized, one.estimated_rows)
        };
        assert_eq!(is("plain"), (false, false, Some(3000)));
        assert_eq!(
            is("no_order"),
            (false, false, Some(3000)),
            "filled by the view that keeps its rows there"
        );
        assert_eq!(is("seen"), (true, false, None));
        assert_eq!((is("kept").0, is("kept").1), (true, true));
        assert_eq!((is("kept_there").0, is("kept_there").1), (true, true));
        assert!(!is("words").0);
        let dictionaries: Vec<_> = listed.iter().filter(|t| t.dictionary).map(|t| &t.label).collect();
        assert_eq!(dictionaries, ["words"]);
        assert_eq!(is("it's \"odd\" `one` \\ ü"), (false, false, Some(0)));
        // The table the server made for the view's rows isn't one of theirs.
        assert_eq!(listed.len(), KINDS.len() + 2, "{listed:#?}");
        assert!(listed.iter().all(|t| t.label == t.table.name && t.partition_of.is_none()));

        let databases = db.session.catalog().databases().await.unwrap();
        assert!(databases.contains(&db.to.database), "{databases:?}");
        assert!(!databases.iter().any(|d| d.eq_ignore_ascii_case("system") || d == "information_schema"));
        db.drop().await;
    }
}

/// A column that's worked out is there, and can't be typed into; one that's only there as a row
/// goes in can't be read at all.
#[tokio::test]
async fn the_columns_are_those_that_can_be_read() {
    for to in servers() {
        let mut db = Own::new(&to, "columns").await;
        db.run(
            "CREATE TABLE t (a UInt8 DEFAULT 1, raw String EPHEMERAL, twice UInt16 MATERIALIZED a * 2, \
             n String DEFAULT upper(raw), half Float32 ALIAS a / 2, `odd \\`one\\`` Nullable(Int8)) ORDER BY a",
        )
        .await;
        db.run("INSERT INTO t (a, raw) VALUES (3, 'three'), (4, 'four')").await;
        let shape = db.shape("t").await;
        let columns: Vec<(&str, bool)> =
            shape.columns.iter().map(|c| (c.name.as_str(), c.generated)).collect();
        let expected = [("a", false), ("twice", true), ("n", false), ("half", true), ("odd `one`", false)];
        assert_eq!(columns, expected);
        assert_eq!(db.pages("t", 10).await, [["3", "6", "THREE", "1.5", "∅"], ["4", "8", "FOUR", "2", "∅"]]);
        let s = db.structure("t").await;
        let told: Vec<_> =
            s.columns.iter().map(|c| (c.default.as_deref(), c.automatic, c.nullable)).collect();
        assert_eq!(
            told,
            [
                (Some("1"), None, false),
                (Some("EPHEMERAL"), None, false),
                (None, Some("generated"), false),
                (Some("upper(raw)"), None, false),
                (None, Some("generated"), false),
                (None, None, true),
            ]
        );
        db.drop().await;
    }
}

/// Every row comes once, whatever kind of table it's in and however many pieces that has, and
/// again just the same.
#[tokio::test]
async fn pages_have_every_row_once_from_any_kind_of_table() {
    for to in servers() {
        let mut db = Own::new(&to, "pages").await;
        one_of_each(&mut db).await;
        for (name, _, addressed) in KINDS {
            let shape = db.shape(name).await;
            assert_eq!(names(&shape), ["n", "s"], "{name}");
            assert_eq!(!shape.key.is_empty(), *addressed, "{name}");
            assert_eq!((shape.rows, shape.rows_exact), (3000, true), "{name}");
            let read = db.pages(name, 700).await;
            let mut numbers: Vec<u32> = read.iter().map(|row| row[0].parse().unwrap()).collect();
            numbers.sort_unstable();
            assert!(numbers.iter().copied().eq(0..3000), "{name}: not every row once");
            assert!(read == db.pages(name, 700).await, "{name}: in another order the next time");
            // Sorted by what many of them share, from the lowest and from the highest.
            for order in ["s", "s DESC"] {
                let reader = db.session.read_only();
                let view = RowsView { filter: "n < 2000".into(), order: order.into() };
                let (mut seen, at) = (BTreeSet::new(), db.at(name));
                for page in 0..4 {
                    let rows = browse::filtered_page(&reader, &at, &shape, &view, page * 500, 500, None);
                    let rows = rows.await.unwrap_or_else(|f| panic!("{name}: {f:?}"));
                    seen.extend(rows.iter().map(|row| row[0].clone()));
                }
                assert_eq!(seen.len(), 2000, "{name} by {order}");
                reader.close().await;
            }
        }
        db.drop().await;
    }
}

/// A table's first pages come from where they're kept, however big it is, so they're in the order
/// it's kept in: what it's sorted by, where that can be said.
#[tokio::test]
async fn a_table_is_shown_in_the_order_it_s_kept_in() {
    const SORTED: &[(&str, &str, &[&str])] = &[
        ("one", "ORDER BY b", &["b"]),
        ("two", "ORDER BY (b, a)", &["b", "a"]),
        ("worked_out", "ORDER BY (toYYYYMM(d), `odd one`)", &["toYYYYMM(d)", "`odd one`"]),
        ("in_brackets", "ORDER BY (a % 3, intDiv(a, abs(4)), b)", &["a % 3", "intDiv(a, abs(4))", "b"]),
        ("none", "ORDER BY tuple()", &[]),
        ("falling", "ORDER BY (b DESC, a) SETTINGS allow_experimental_reverse_key = 1", &[]),
        ("part_of_it", "PRIMARY KEY b ORDER BY (b, a)", &["b", "a"]),
    ];
    for to in servers() {
        let mut db = Own::new(&to, "sorted").await;
        for (name, how, order) in SORTED {
            db.run(&format!("CREATE TABLE {name} (a UInt32, b String, d Date, `odd one` UInt8) {how}")).await;
            db.run(&format!("SYSTEM STOP MERGES {name}")).await;
            for from in [300, 0, 600] {
                db.run(&format!(
                    "INSERT INTO {name} SELECT number + {from} AS i, toString(i % 11), \
                     toDate('2026-01-01') + i % 90, i % 5 FROM numbers(300)"
                ))
                .await;
            }
            let shape = db.shape(name).await;
            assert_eq!(shape.order, *order, "{name}");
            let read: Vec<String> =
                db.pages(name, 200).await.into_iter().map(|mut row| row.remove(0)).collect();
            assert_eq!(read.len(), 900, "{name}");
            if !order.is_empty() {
                // The same as the server puts them in, as far as the order says.
                let by = order.join(", ");
                let place = |sql: &str| format!("SELECT toString(groupArray(p)) FROM ({sql})");
                let ranked = format!("SELECT a, dense_rank() OVER (ORDER BY {by}) AS p FROM {name}");
                let list = read.join(", ");
                let shown = place(&format!("SELECT p FROM ({ranked}) ORDER BY indexOf([{list}], a)"));
                let sorted = place(&format!("SELECT p FROM ({ranked}) ORDER BY p"));
                let (shown, sorted) = (db.run(&shown).await, db.run(&sorted).await);
                assert_eq!(rows(&shown), rows(&sorted), "{name}");
            }
        }
        db.drop().await;
    }
}

/// A column can have the name of the address itself, and then there's none to go by.
#[tokio::test]
async fn a_column_named_as_the_address_is_only_a_column() {
    for to in servers() {
        let mut db = Own::new(&to, "named").await;
        // Not every version makes one.
        if query::run(&mut db.tab, "CREATE TABLE t (_part String, n UInt8) ORDER BY n", None).await.is_ok() {
            db.run("INSERT INTO t VALUES ('mine', 1), ('mine', 2)").await;
            let shape = db.shape("t").await;
            assert!(shape.key.is_empty(), "{:?}", shape.key);
            assert_eq!(db.pages("t", 1).await.len(), 2);
        }
        db.drop().await;
    }
}

/// A long value is read by its row's address. Once the server has put pieces together that's
/// another row's or none's, and it's said to be so.
#[tokio::test]
async fn a_long_value_is_read_by_where_its_row_is() {
    for to in servers() {
        let mut db = Own::new(&to, "address").await;
        db.run("CREATE TABLE t (a UInt32, s String) ORDER BY a").await;
        db.run("SYSTEM STOP MERGES t").await;
        for from in [0, 10] {
            let long = format!("repeat(toString((number + {from}) % 10), 5000) || 'é'");
            db.run(&format!("INSERT INTO t SELECT number + {from}, {long} FROM numbers(10)")).await;
        }
        let (at, shape) = (db.at("t"), db.shape("t").await);
        let page = browse::page(&db.session, &at, &shape, 0, 100, None).await.unwrap();
        assert_eq!(page.len(), 20);
        for row in &page {
            let key = shape.row_key(db.session.dialect(), row).unwrap();
            let value = browse::full_value(&db.session, &at, &shape, &key, 1, 10_000).await.unwrap();
            let digit = row[0].as_deref().unwrap().chars().last().unwrap().to_string();
            assert_eq!((value.0, value.1.unwrap().text), (5001, format!("{}é", digit.repeat(5000))));
        }
        let key = shape.row_key(db.session.dialect(), &page[15]).unwrap();
        db.run("SYSTEM START MERGES t").await;
        db.run("OPTIMIZE TABLE t FINAL").await;
        let moved = browse::full_value(&db.session, &at, &shape, &key, 1, 10_000).await.unwrap_err();
        assert_eq!(moved.message, "The server has moved this row, or it's gone; reload the table.");
        db.drop().await;
    }
}

/// A projection keeps a table's rows again in another order, and the server may answer from it.
/// An address is still the row's own: it finds that row and no other, however the page came to
/// be. A login that can't have projections left out has no addresses there.
#[tokio::test]
async fn a_row_s_address_is_its_own_in_a_table_with_projections() {
    for to in servers() {
        let mut db = Own::new(&to, "projections").await;
        let user = own("projections");
        for (name, times) in [("short", 3), ("long", 5000)] {
            db.run(&format!(
                "CREATE TABLE {name} (a UInt32, s String, PROJECTION by_s (SELECT * ORDER BY s), \
                 PROJECTION counted (SELECT s, count() GROUP BY s)) ORDER BY a"
            ))
            .await;
            db.run(&format!("SYSTEM STOP MERGES {name}")).await;
            for from in [0, 10, 20] {
                db.run(&format!(
                    "INSERT INTO {name} SELECT number + {from}, repeat(toString(9 - number), {times}) \
                     FROM numbers(10)"
                ))
                .await;
            }
            let (at, shape, d) = (db.at(name), db.shape(name).await, db.session.dialect());
            assert_eq!(shape.key.len(), 2);
            let reader = db.session.read_only();
            for (filter, order) in
                [("", ""), ("", "s"), ("", "s DESC"), ("s > '5'", ""), ("s > '5'", "s"), ("s LIKE '7%'", "a")]
            {
                let view = RowsView { filter: filter.into(), order: order.into() };
                let page = browse::filtered_page(&reader, &at, &shape, &view, 0, 100, None).await.unwrap();
                assert!(page.len() >= 3, "{view:?}");
                for row in &page {
                    let key = shape.row_key(d, row).unwrap();
                    let value = browse::full_value(&db.session, &at, &shape, &key, 0, 100).await;
                    let value = value.unwrap_or_else(|f| panic!("{name} {view:?} {row:?}: {f:?}"));
                    assert_eq!(value.1.unwrap().text, row[0].as_deref().unwrap(), "{name} {view:?}");
                    let value = browse::full_value(&db.session, &at, &shape, &key, 1, 10_000).await;
                    let value = value.unwrap_or_else(|f| panic!("{name} {view:?} {row:?}: {f:?}"));
                    assert_eq!(value.0, times, "{name} {view:?}");
                }
            }
            reader.close().await;
        }
        db.run("CREATE TABLE none (a UInt32, s String, `projection` String) ORDER BY a").await;
        db.run(&format!("CREATE USER {user} IDENTIFIED BY 'x' SETTINGS readonly = 1")).await;
        db.run(&format!("GRANT SELECT ON {}.* TO {user}", db.to.database)).await;
        let theirs = Address { user: user.clone(), password: "x".to_owned(), ..db.to.clone() };
        let theirs = session(&theirs).await;
        for (name, addresses) in [("none", 2), ("short", 0)] {
            let shape = browse::shape(&theirs, &db.at(name), None).await.unwrap();
            assert_eq!(shape.key.len(), addresses, "{name}");
        }
        theirs.close().await;
        db.run(&format!("DROP USER {user}")).await;
        db.drop().await;
    }
}

/// A login that may read some of a table's columns sees those, and pages through them.
#[tokio::test]
async fn a_login_with_some_of_the_columns_reads_those() {
    for to in servers() {
        let mut db = Own::new(&to, "narrow").await;
        let user = own("narrow");
        db.run("CREATE TABLE t (id UInt32, secret String, a String, b String) ORDER BY (id, secret)").await;
        db.run("CREATE TABLE hidden (id UInt32) ORDER BY id").await;
        for from in [500, 0] {
            db.run(&format!(
                "INSERT INTO t SELECT number + {from}, 'secret', 'a', toString(number + {from}) FROM numbers(500)"
            ))
            .await;
        }
        db.run(&format!("CREATE USER {user} IDENTIFIED BY 'x'")).await;
        db.run(&format!("GRANT SELECT(a, b) ON {}.t TO {user}", db.to.database)).await;
        let theirs = Address { user: user.clone(), password: "x".to_owned(), ..db.to.clone() };
        let theirs = Own {
            session: session(&theirs).await,
            tab: session(&theirs).await.console().await.unwrap(),
            to: theirs,
            cloud: false,
        };

        let listed: Vec<String> = theirs.listed().await.into_iter().map(|t| t.table.name).collect();
        assert_eq!(listed, ["t"]);
        let shape = theirs.shape("t").await;
        assert_eq!(names(&shape), ["a", "b"]);
        assert!(shape.key.is_empty() && shape.order.is_empty(), "{shape:?}");
        let mut read: Vec<u32> =
            theirs.pages("t", 300).await.iter().map(|row| row[1].parse().unwrap()).collect();
        read.sort_unstable();
        assert!(read.into_iter().eq(0..1000), "not every row once");
        // Its structure is what of it they may see, or a word on why there's none.
        match structure::structure(&theirs.session, &theirs.at("t")).await {
            Ok(s) => {
                let said = format!("{s:?}");
                assert!(s.columns.iter().all(|c| c.name != "secret") || !s.ddl.is_empty(), "{said}");
            }
            Err(f) => assert!(f.message.contains("privileges") || f.message.contains("rights"), "{f:?}"),
        }
        theirs.tab.discard();
        theirs.session.close().await;
        db.run(&format!("DROP USER {user}")).await;
        db.drop().await;
    }
}

#[tokio::test]
async fn a_table_s_structure_is_what_the_server_says_of_it() {
    for to in servers() {
        let mut db = Own::new(&to, "structure").await;
        db.run(
            "CREATE TABLE events (\
               id UInt64 COMMENT 'it''s its, number',\
               `at` DateTime CODEC(Delta, ZSTD(3)),\
               kind LowCardinality(Nullable(String)) DEFAULT 'view',\
               `odd, (one)` Enum8('a,b' = 1, 'c)' = 2) TTL at + INTERVAL 1 DAY,\
               tags Array(String),\
               size UInt32,\
               INDEX by_size (size, id) TYPE minmax GRANULARITY 4,\
               INDEX tagged tags TYPE bloom_filter(0.01) GRANULARITY 1,\
               INDEX lowered lower(assumeNotNull(kind)) TYPE set(100) GRANULARITY 2,\
               PROJECTION by_kind (SELECT kind, count() GROUP BY kind),\
               CONSTRAINT some_size CHECK size > 0,\
               CONSTRAINT promised ASSUME size < 1000000\
             ) ENGINE = ReplacingMergeTree(size) PARTITION BY (toYYYYMM(at), size % 2) \
             PRIMARY KEY (id) ORDER BY (id, `at`) TTL at + INTERVAL 90 DAY \
             SETTINGS index_granularity = 1024, deduplicate_merge_projection_mode = 'drop' COMMENT 'What happened'",
        )
        .await;
        db.run("CREATE MATERIALIZED VIEW sizes ENGINE = SummingMergeTree ORDER BY id AS SELECT id, size FROM events").await;
        db.run("CREATE TABLE elsewhere (id UInt64, size UInt32) ORDER BY id").await;
        db.run("CREATE MATERIALIZED VIEW sent TO elsewhere AS SELECT id, size FROM events").await;
        db.run("CREATE VIEW large AS SELECT id FROM events WHERE size > 10").await;
        db.run("INSERT INTO events (id, at, size) VALUES (1, now(), 5)").await;

        let s = db.structure("events").await;
        let columns: Vec<_> =
            s.columns.iter().map(|c| (c.name.as_str(), c.nullable, c.default.as_deref())).collect();
        assert_eq!(
            columns,
            [
                ("id", false, None),
                ("at", false, None),
                ("kind", true, Some("'view'")),
                ("odd, (one)", false, None),
                ("tags", false, None),
                ("size", false, None),
            ]
        );
        assert_eq!(s.columns[0].comment.as_deref(), Some("it's its, number"));
        assert!(s.columns.iter().all(|c| !c.primary_key), "two rows can have one key");
        let indexes: Vec<_> = s
            .indexes
            .iter()
            .map(|i| (i.name.as_str(), i.columns.as_str(), i.covers.join(","), i.method.as_deref().unwrap()))
            .collect();
        assert_eq!(
            indexes,
            [
                ("by_size", "size, id", "size,id".to_owned(), "minmax"),
                ("tagged", "tags", "tags".to_owned(), "bloom_filter(0.01)"),
                ("lowered", "lower(assumeNotNull(kind))", String::new(), "set(100)"),
            ]
        );
        assert!(s.indexes.iter().all(|i| i.kind == IndexKind::Index && !i.unique));
        let checks: Vec<_> =
            s.checks.iter().map(|c| (c.name.as_deref().unwrap(), c.expression.as_str())).collect();
        assert_eq!(checks, [("some_size", "size > 0")]);
        assert!(s.foreign_keys.is_empty() && s.referenced_by.is_empty() && s.triggers.is_empty());
        let mut views: Vec<_> = s.views.iter().map(|v| (v.label.as_str(), v.materialized)).collect();
        views.sort_unstable();
        // A plain one too: it can't be read once a column it names is gone.
        assert_eq!(views, [("large", false), ("sent", true), ("sizes", true)]);

        // What's new to its page (design/clickhouse.html).
        let storage = s.storage.as_ref().unwrap();
        let facts: Vec<(&str, &str)> = storage.facts.iter().map(|(what, is)| (*what, is.as_str())).collect();
        assert_eq!(
            facts,
            [
                ("Engine", "ReplacingMergeTree(size)"),
                ("Sorted by", "id, at"),
                ("Index on", "id"),
                ("Split by", "toYYYYMM(at), size % 2"),
                ("Rows deleted at", "at + toIntervalDay(90)"),
            ]
        );
        assert_eq!(storage.sorted_by, [Some(0), Some(1)]);
        let split: Vec<_> = storage.split_by.iter().map(|i| s.columns[*i].name.as_str()).collect();
        assert_eq!(split, ["at", "size"]);
        assert!(s.details[0].ends_with(" on disk"), "{:?}", s.details);
        assert_eq!(s.details[1], "ReplacingMergeTree(size)");

        // The SQL is the server's own, which makes the table again, and each thing knows its lines.
        assert!(s.ddl.starts_with(&format!("CREATE TABLE {}.events\n(\n", db.to.database)), "{}", s.ddl);
        let lines: Vec<&str> = s.ddl.lines().collect();
        let of = |item: Item| {
            let at: Vec<&str> =
                s.lines.iter().zip(&lines).filter(|(l, _)| l.contains(&item)).map(|(_, l)| *l).collect();
            assert_eq!(at.len(), 1, "{item:?}: {:?}", s.lines);
            at[0].trim().to_owned()
        };
        assert!(of(Item::Column(0)).starts_with("`id` UInt64"));
        assert!(of(Item::Column(3)).starts_with("`odd, (one)` Enum8("));
        assert!(of(Item::Index(1)).starts_with("INDEX tagged "));
        assert!(of(Item::Check(0)).starts_with("CONSTRAINT some_size CHECK"));
        db.run("RENAME TABLE events TO was").await;
        db.run(&s.ddl).await;
        assert_eq!(db.structure("events").await.ddl, s.ddl);

        // A view has none of it, but one that keeps its rows says where and how.
        let large = db.structure("large").await;
        assert_eq!((large.storage.is_none(), large.columns.len()), (true, 1));
        assert!(large.ddl.contains("CREATE VIEW"), "{}", large.ddl);
        let sizes = db.structure("sizes").await.storage.unwrap();
        assert_eq!(sizes.facts, [("Engine", "SummingMergeTree".to_owned()), ("Sorted by", "id".to_owned())]);
        let sent = db.structure("sent").await.storage.unwrap();
        assert_eq!(sent.facts[1], ("Kept in", format!("{}.elsewhere", db.to.database)));
        db.drop().await;
    }
}

/// One without an address, an order or a size has a structure all the same.
#[tokio::test]
async fn any_kind_of_table_has_a_structure() {
    for to in servers() {
        let mut db = Own::new(&to, "any_kind").await;
        one_of_each(&mut db).await;
        for (name, make, _) in KINDS {
            let mut table = db.at(name);
            table.is_view = make.contains(" VIEW ");
            let s =
                structure::structure(&db.session, &table).await.unwrap_or_else(|f| panic!("{name}: {f:?}"));
            assert_eq!(s.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["n", "s"], "{name}");
            assert!(s.ddl.starts_with("CREATE ") && s.ddl.ends_with(';'), "{name}: {}", s.ddl);
            assert_eq!(s.storage.is_none(), *name == "seen", "{name}");
            let marked: Vec<usize> = s
                .lines
                .iter()
                .flatten()
                .filter_map(|i| match i {
                    Item::Column(at) => Some(*at),
                    _ => None,
                })
                .collect();
            assert_eq!(marked, [0, 1], "{name}: {}", s.ddl);
        }
        let gone = structure::structure(&db.session, &db.at("nowhere")).await.unwrap_err();
        assert!(gone.message.contains("nowhere"), "{gone:?}");
        let gone = browse::shape(&db.session, &db.at("nowhere"), None).await.unwrap_err();
        assert_eq!(gone.message, "nowhere isn't there any more");
        db.drop().await;
    }
}

#[tokio::test]
async fn a_function_someone_made_is_shown_with_its_sql() {
    for to in servers() {
        let mut db = Own::new(&to, "functions").await;
        let name = own("added up");
        db.run(&format!("CREATE FUNCTION `{name}` AS (x, `the other`) -> x + `the other`")).await;
        let listed = routines::list(&db.session).await.unwrap();
        let found = listed.iter().find(|o| o.name == name).expect("it's listed");
        let told = routines::routine(&db.session, found).await.unwrap();
        assert_eq!(told.args.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["x", "the other"]);
        assert_eq!(told.facts, [("Written in", "SQL".to_owned())]);
        // Its SQL puts it back as it is, and what's offered to call it with does.
        db.run(told.definition.as_deref().unwrap().trim_end_matches(';')).await;
        let call = told.call.unwrap();
        assert!(call.sql.contains(&format!("`{name}`(")), "{call:?}");
        db.run(&format!("DROP FUNCTION `{name}`")).await;
        assert!(routines::routine(&db.session, found).await.is_err(), "it's gone");
        db.drop().await;
    }
}

/// What the AI's told of a table is what matters most to a query of it here: what it's sorted by.
/// It's read again once anything of that changes, and not for a row.
#[tokio::test]
async fn the_ai_is_told_how_tables_are_kept() {
    for to in servers() {
        let mut db = Own::new(&to, "told").await;
        db.run(
            "CREATE TABLE visits (day Date, `user id` UInt64, url String, INDEX u url TYPE bloom_filter) \
             ENGINE = ReplacingMergeTree PARTITION BY toYYYYMM(day) ORDER BY (day, `user id`)",
        )
        .await;
        db.run("CREATE VIEW today AS SELECT * FROM visits WHERE day = today()").await;
        let text = check::schema_text(&db.session, 100_000).await.unwrap();
        for told in [
            "visits",
            "day Date",
            "user id",
            "UInt64",
            "ReplacingMergeTree",
            "sorted by day, `user id`",
            "toYYYYMM(day)",
            "today",
        ] {
            assert!(text.contains(told), "{told} isn't in\n{text}");
        }
        let mark = check::schema_mark(&db.session).await.unwrap();
        assert!(mark.is_some());
        db.run("INSERT INTO visits VALUES (today(), 1, 'swordfish')").await;
        assert_eq!(check::schema_mark(&db.session).await.unwrap(), mark, "a row isn't the schema");
        assert!(!check::schema_text(&db.session, 100_000).await.unwrap().contains("swordfish"));
        let mut last = mark;
        for change in [
            "ALTER TABLE visits ADD COLUMN n UInt8",
            "ALTER TABLE visits COMMENT COLUMN n 'how many'",
            "ALTER TABLE visits MODIFY ORDER BY (day, `user id`)",
            "ALTER TABLE visits DROP INDEX u",
            "CREATE OR REPLACE VIEW today AS SELECT day FROM visits",
            "DROP VIEW today",
        ] {
            db.run(change).await;
            let now = check::schema_mark(&db.session).await.unwrap();
            assert!(now != last || change.contains("MODIFY ORDER BY"), "{change} didn't move it");
            last = now;
        }
        db.drop().await;
    }
}

/// JSON of a column that's always there, where the tests every database has take one that can be
/// missing.
#[tokio::test]
async fn json_is_found_by_what_it_says() {
    for to in servers() {
        let mut db = Own::new(&to, "json").await;
        db.run("CREATE TABLE t (id UInt8, d JSON, typed JSON(a UInt8)) ORDER BY id").await;
        db.run(r#"INSERT INTO t VALUES (0, '{"a": 1, "b": [true, null, "x"]}', '{"a": 1}'), (1, '{"a": 1.5}', '{"a": 2}'), (2, '{}', '{"b": "it''s"}')"#).await;
        let (at, shape, d) = (db.at("t"), db.shape("t").await, db.session.dialect());
        let page = browse::page(&db.session, &at, &shape, 0, 10, None).await.unwrap();
        let reader = db.session.read_only();
        for (id, row) in page.iter().enumerate() {
            for column in [1, 2] {
                let picked = shape.copied(d, row, column).unwrap();
                let filtered = FilterColumn::new(d, db.session.can(), &shape.columns[column], None);
                let conditions = value_conditions(d, &filtered.holding(picked.form), Some(&picked.text));
                let view = RowsView { filter: conditions[0].clone(), order: String::new() };
                let found = browse::filtered_page(&reader, &at, &shape, &view, 0, 10, None).await;
                let found = found.unwrap_or_else(|f| panic!("{view:?}: {f:?}"));
                let ids: Vec<_> = found.iter().map(|row| row[0].as_deref().unwrap().to_owned()).collect();
                assert_eq!(ids, [id.to_string()], "{}", conditions[0]);
            }
        }
        reader.close().await;
        db.drop().await;
    }
}

/// A query's own `SETTINGS` go with it where it's run again to be exported, or planned, and give
/// the rows they gave in its tab. The reading side refuses them in the query itself.
#[tokio::test]
async fn a_query_s_settings_go_with_it() {
    for to in servers() {
        let mut db = Own::new(&to, "settings").await;
        for sql in [
            "CREATE TABLE t (id UInt8, s String) ENGINE = ReplacingMergeTree PARTITION BY id ORDER BY id",
            "SYSTEM STOP MERGES t",
            "INSERT INTO t VALUES (1, 'old'), (2, 'other')",
            "INSERT INTO t VALUES (1, 'new')",
        ] {
            db.run(sql).await;
        }
        let reader = db.session.read_only();
        for (sql, lasts) in [
            ("SELECT s FROM t ORDER BY ALL", vec!["new", "old", "other"]),
            ("SELECT s FROM t ORDER BY ALL SETTINGS final = 1", vec!["new", "other"]),
            (
                "SELECT s FROM t ORDER BY ALL SETTINGS final = true, max_threads = 2 -- the last of each",
                vec!["new", "other"],
            ),
            // One of the app's own isn't given up: it's how a missing value is told from text.
            ("SELECT NULL SETTINGS format_tsv_null_representation = 'new'", vec!["∅"]),
        ] {
            let rows = export::Rows::Query { sql: sql.to_owned() };
            let mut read = Vec::new();
            export::read(&reader, &rows, &Stop::new(), |row| {
                read.push(row[0].as_deref().unwrap_or("∅").to_owned());
                Ok(())
            })
            .await
            .unwrap_or_else(|f| panic!("{sql}: {f:?}"));
            assert_eq!(read, lasts, "{sql}");
            let plan = check::explain(&db.session, sql).await.unwrap_or_else(|f| panic!("{sql}: {f:?}"));
            assert_eq!(plan.text.contains("Granules: "), sql.contains("FROM t"), "{}", plan.text);
        }
        // What it says of only reading is never its own to say.
        for sql in
            ["SELECT s FROM t SETTINGS readonly = 0", "SELECT s FROM t SETTINGS final = 1, readonly = 2"]
        {
            let rows = export::Rows::Query { sql: sql.to_owned() };
            let refused = export::read(&reader, &rows, &Stop::new(), |_| Ok(())).await.unwrap_err();
            assert!(refused.message.contains("readonly"), "{refused:?}");
        }
        // Nor does the AI's count take any.
        let refused = check::count(&db.session, "SELECT count() FROM t SETTINGS final = 1").await;
        assert!(refused.is_err(), "{refused:?}");
        reader.close().await;
        db.drop().await;
    }
}

/// A number shown in the grid, or written by the AI, finds its row, as every database's does.
/// The oldest server reads one in quotes a step off, so `'1.14'` found nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_number_finds_its_rows() {
    for to in servers() {
        let mut db = Own::new(&to, "numbers").await;
        crate::db::tests::numbers_find_their_rows(&db.session, "ClickHouse").await;
        for sql in values::tests::parts("Nullable(Float32)", "Nullable(Float64)") {
            db.run(&sql).await;
        }
        let reader = db.session.read_only();
        let schema = db.at("ottosql_ai_parts").schema;
        for float_casts in [true, false] {
            let can = Can { float_casts, ..db.session.can() };
            let wrong = values::tests::numbers_find_their_rows(&reader, schema.as_deref(), can).await;
            assert!(wrong > 8, "{wrong} needed it");
        }
        // Each price there is, worked out by the server and so never read from text.
        db.run("CREATE TABLE prices (n UInt32, d Float64, f Float32, e Decimal(9, 2)) ORDER BY n").await;
        db.run("INSERT INTO prices SELECT number, number / 100, number / 100, toDecimal32(number, 2) / 100 FROM numbers(300)").await;
        let (at, shape, d) = (db.at("prices"), db.shape("prices").await, db.session.dialect());
        let page = browse::page(&db.session, &at, &shape, 0, 300, None).await.unwrap();
        for column in [1, 2, 3] {
            let filtered = FilterColumn::new(d, db.session.can(), &shape.columns[column], None);
            let each: Vec<String> = page
                .iter()
                .map(|row| value_conditions(d, &filtered, row[column].as_deref())[0].clone())
                .map(|condition| format!("(SELECT count() FROM {} WHERE {condition})", d.qualified(&at)))
                .collect();
            for some in each.chunks(50) {
                let sql = format!("SELECT {}", some.join(", "));
                let mut found = check::lookup(&reader, &sql, 1).await;
                // Its limit is a short one, for someone who waits: a busy computer can pass it.
                for _ in 0..4 {
                    if found.as_ref().is_err_and(|f| f.message.starts_with("It took longer than")) {
                        found = check::lookup(&reader, &sql, 1).await;
                    }
                }
                let found = found.unwrap();
                let missed: Vec<_> =
                    found.rows[0].iter().zip(some).filter(|(n, _)| n.as_deref() != Some("1")).collect();
                assert!(missed.is_empty(), "{missed:?}");
            }
        }
        reader.close().await;
        db.drop().await;
    }
}

// ---- What the lists in the app know of a server's functions ------------------------

/// Tables that only have what's asked for, or are of the server's own: anything else that a new
/// version can read from is to be looked at, and added to one side or the other.
const HARMLESS: &[&str] = &[
    "SQLStandardValues",
    "dictionary",
    "format",
    "fuzzJSON",
    "fuzzQuery",
    "generateRandom",
    "generateSeries",
    "generate_series",
    "merge",
    "mergeTreeAnalyzeIndexes",
    "mergeTreeAnalyzeIndexesUUID",
    "mergeTreeCodecBlockCounts",
    "mergeTreeIndex",
    // ClickHouse Cloud's, for itself.
    "mergeTreeParts",
    "mergeTreeProjection",
    "mergeTreeTextIndex",
    "null",
    "numbers",
    "numbers_mt",
    "obfuscate",
    "primes",
    "prometheusQuery",
    "prometheusQueryRange",
    "timeSeriesData",
    "timeSeriesMetricFamilies",
    "timeSeriesMetrics",
    "timeSeriesSamples",
    "timeSeriesSelector",
    "timeSeriesTags",
    "timeSeriesTimeRanges",
    "traceView",
    "values",
    "view",
    "viewIfPermitted",
    "zeros",
    "zeros_mt",
];

/// A function that reads a file, asks another server or an AI service, or waits, is refused in a
/// filter and in what's sent to be explained, whatever its name's case.
#[tokio::test]
async fn functions_that_act_are_known_in_every_version() {
    for to in servers() {
        let db = Own::new(&to, "acting").await;
        let ask = |sql: &'static str| async {
            let mut tab = db.session.console().await.unwrap();
            let found = run(&mut tab, sql).await;
            found.rows.iter().map(|row| row[0].as_deref().unwrap().to_owned()).collect::<Vec<_>>()
        };
        let d = db.session.dialect();
        let refused = |filter: &str| check::filter_text(filter, d).is_err();
        let tables = ask("SELECT name FROM system.table_functions ORDER BY name").await;
        assert!(tables.len() > 50, "{tables:?}");
        let unknown: Vec<&String> = tables
            .iter()
            .filter(|name| {
                !HARMLESS.contains(&name.as_str())
                    && !refused(&format!("(SELECT count() FROM {name}(1)) = 0"))
            })
            .collect();
        assert!(unknown.is_empty(), "tables that are read from elsewhere: {unknown:#?}");
        for name in ["url", "file", "remote", "s3", "mysql", "executable"] {
            let shout = name.to_uppercase();
            assert!(refused(&format!("n IN (SELECT * FROM {shout}('x'))")), "{shout}");
        }
        // By their names, for those a later version has.
        let waits = ask("SELECT name FROM system.functions WHERE origin = 'System' AND \
             match(name, '^(ai[A-Z]|sleep|file$|llm|embed)') ORDER BY name")
        .await;
        assert!(waits.iter().any(|n| n == "sleep"), "{waits:?}");
        let let_by: Vec<&String> = waits.iter().filter(|name| !refused(&format!("{name}(1) = 0"))).collect();
        assert!(let_by.is_empty(), "{let_by:#?}");
        db.drop().await;
    }
}

/// Each function that autocomplete offers is one the server has, as it's written, and so is each
/// that the filter panel's Ask may call.
#[tokio::test]
async fn functions_offered_are_there() {
    for to in servers() {
        let mut db = Own::new(&to, "offered").await;
        let known = db.run("SELECT name, toString(case_insensitive) FROM system.functions").await;
        let known: Vec<(String, bool)> =
            rows(&known).into_iter().map(|row| (row[0].to_owned(), row[1] == "1")).collect();
        let ends = db.run("SELECT name FROM system.aggregate_function_combinators").await;
        let ends: Vec<String> = rows(&ends).into_iter().map(|row| row[0].to_owned()).collect();
        let there = |name: &str| {
            let is = |name: &str| {
                known.iter().any(|(own, any_case)| own == name || *any_case && own.eq_ignore_ascii_case(name))
            };
            is(name) || ends.iter().any(|end| name.strip_suffix(end.as_str()).is_some_and(is))
        };
        // Written as functions, and part of its SQL instead.
        let syntax = ["cast", "extract", "exists", "coalesce", "count", "interval"];
        let d = crate::db::dialect::Dialect::Clickhouse;
        let missing: Vec<&str> =
            crate::editor::functions(d).filter(|name| !there(name) && !syntax.contains(name)).collect();
        assert!(missing.is_empty(), "offered: {missing:#?}");
        db.drop().await;
    }
}
