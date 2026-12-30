//! Importing into real servers ([`super::real`]): that a value which wouldn't be stored as it's
//! written is told before, that all of a file goes in or none of it, and what's said when it
//! doesn't. Each test has a database of its own, which it drops.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use super::super::import::insert_sql;
use super::super::made::{Made, changed, changed_there, stays};
use super::real::servers;
use super::tables::Own;
use super::*;
use crate::db::dialect::Dialect;
use crate::db::import::{Column, Conflict, Left, Load, Refused, write};
use crate::import::{class, misfit};

const D: Dialect = Dialect::Clickhouse;

pub(super) fn load(db: &Own, table: &str, columns: &[(&str, &str)], rows: Vec<Vec<Option<String>>>) -> Load {
    Load {
        table: db.at(table),
        create: None,
        columns: columns
            .iter()
            .map(|(name, type_name)| Column { type_name: (*type_name).to_owned(), ..Column::from(*name) })
            .collect(),
        key: vec![],
        conflict: Conflict::Stop,
        // The first row of a file is its columns' names.
        rows: (2..).zip(rows).collect(),
    }
}

pub(super) fn some(values: &[&str]) -> Vec<Option<String>> {
    values.iter().map(|v| Some((*v).to_owned())).collect()
}

pub(super) async fn bring(db: &Own, load: &Load) -> Result<u64, Refused> {
    write(&db.session, load, &AtomicBool::new(false), |_| {}).await
}

impl Own {
    pub(super) async fn one(&mut self, sql: &str) -> String {
        rows(&self.run(sql).await)[0][0].to_owned()
    }

    pub(super) async fn count(&mut self, table: &str) -> u64 {
        self.one(&format!("SELECT count() FROM {table}")).await.parse().unwrap()
    }
}

/// Every type a column can have that text makes, but for the lists.
#[rustfmt::skip]
pub(super) const TYPES: &[&str] = &[
    "Int8", "Int16", "Int32", "Int64", "Int128", "Int256", "UInt8", "UInt16", "UInt32", "UInt64", "UInt128",
    "UInt256", "Float32", "Float64", "BFloat16", "Decimal(9, 2)", "Decimal(4, 4)", "Decimal(18, 0)",
    "Decimal(38, 20)", "Decimal(76, 38)", "Bool", "String", "FixedString(3)", "FixedString(20)", "Date",
    "Date32", "DateTime", "DateTime('UTC')", "DateTime('Europe/Berlin')", "DateTime64(3)",
    "DateTime64(3, 'UTC')", "DateTime64(9, 'America/New_York')", "Time", "Time64(3)", "UUID", "IPv4",
    "IPv6", "Enum8('a' = 1, '2' = 3, 'it\\'s' = 4)", "Enum16('true' = -5, '' = 0)", "JSON",
];

/// Written every way a file may have one, the nearest there is to each type's ends among them.
#[rustfmt::skip]
pub(super) const VALUES: &[&str] = &[
    "", " ", "0", "-0", "+0", "00", "1", "-1", "+1", "2", "5", " 5", "5 ", "\t5", "05", "007", "+5", "1.0",
    "1.5", "-1.5", "1.50", "1.145", "1.005", "0.1", "0.3", ".5", "5.", "0.0001", "0.00001", "127", "128",
    "-128", "-129", "255", "256", "300", "32767", "32768", "-32768", "-32769", "65535", "65536",
    "2147483647", "2147483648", "-2147483648", "-2147483649", "4294967295", "4294967296",
    "9007199254740993", "9223372036854775807", "9223372036854775808", "-9223372036854775808",
    "-9223372036854775809", "18446744073709551615", "18446744073709551616",
    "170141183460469231731687303715884105727", "170141183460469231731687303715884105728",
    "340282366920938463463374607431768211455", "340282366920938463463374607431768211456", "9999999.99",
    "10000000", "-9999999.99", "0.9999", "1e3", "1E3", "1e-3", "1.5e2", "1e20", "1e38", "1e39", "3.5e38",
    "1e-40", "1e-46", "1e300", "1e308", "1e309", "1e-310", "5e-324", "1e-400", "0.1234567890123456789",
    "1.23456789012345678901", "1.234567890123456789012", "0.30000000000000004", "16777217", "3.4028235e38",
    "inf", "-inf", "nan", "NaN", "Infinity", "0x10", "1_000", "1,000", "true", "false", "TRUE", "True", "t",
    "f", "yes", "no", "on", "off", "a", "b", "it's", "é", "éé", "abc", "abcd", "ab\\", "a\nb", "a\tb",
    "'a'", "NULL", "null", "\\N", "1970-01-01", "1969-12-31", "1900-01-01", "1899-12-31", "1925-01-01",
    "2026-02-28", "2026-02-29", "2024-02-29", "2026-02-31", "2026-13-01", "2026-00-10", "2026-1-2",
    "2026-12-23", "20261223", "2149-06-06", "2149-06-07", "2299-12-31", "2300-01-01", "9999-12-31",
    "0000-00-00", "23/12/2026", "12/23/2026", "2026-12-23 13:45:30", "2026-12-23T13:45:30",
    "2026-12-23 13:45", "2026-12-23 13", "2026-12-23 24:00:00", "2026-12-23 13:60:00",
    "2026-12-23 13:45:60", "2026-12-23 13:45:30.123", "2026-12-23 13:45:30.120", "2026-12-23 13:45:30.1234",
    "2026-12-23 13:45:30.0", "2026-12-23 13:45:30.123456789", "2026-12-23 13:45:30.1234567891",
    "2026-12-23T13:45:30Z", "2026-12-23T13:45:30+02:00", "2026-12-23 13:45:30 +02",
    "2026-12-23 13:45:30-0530", "2026-12-23T13:45:30.5+05:30", "2026-12-23 13:45:30 UTC",
    "2026-12-23 13:45:30 PST",
    // Berlin and New York have no such time that day, and two of each of the next.
    "2026-03-29 02:30:00", "2026-03-08 02:30:00", "2026-10-25 02:30:00", "2026-11-01 01:30:00",
    "2026-10-25T02:30:00+01:00", "2026-10-25T02:30:00+02:00", "1970-01-01 00:00:00", "1970-01-01 00:00:01",
    "1969-12-31 23:59:59", "2106-02-07 06:28:15", "2106-02-07 06:28:16", "2262-04-11 23:47:16",
    "2262-04-12 00:00:00", "2299-12-31 23:59:59", "2300-01-01 00:00:00", "1766505600", "1766505600.5",
    "12:34", "12:34:56", "12:34:56.5", "12:34:56.123", "12:34:56.1234", "-12:34:56", "25:00:00",
    "999:59:59", "1000:00:00", "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
    "A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11", "a0eebc999c0b4ef8bb6d6bb9bd380a11",
    "{a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11}", "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a1", "192.168.0.1",
    "192.168.0", "192.168.0.256", "192.168.000.001", "::1", "::", "::ffff:192.168.0.1", "2001:DB8::1",
    "2001:db8:0:0:0:0:0:1", "2001:db8::1::", "{}", "{\"a\":1}", "{\"a\": 1, \"b\": [1, {\"c\": null}]}",
    "{\"a\":1", "[1]", "{\"d\":\"2026-12-23\"}", "{\"n\":1.10}",
];

/// The lists, and values for each. Those of [`KEPT`] and [`CHANGED`] that are lists go through
/// the same test.
pub(super) const LISTS: &[(&str, &[&str])] = &[
    (
        "Array(Int8)",
        &[
            "[]",
            "[1]",
            "[1, 2]",
            "[ 1 ,2 ]",
            "[-128,127]",
            "[128]",
            "[1.0]",
            "[1.5]",
            "['1']",
            "[\"1\"]",
            "[NULL]",
            "x",
        ],
    ),
    ("Array(Nullable(Int8))", &["[]", "[1,NULL]", "[null]", "[300]"]),
    ("Array(Array(String))", &["[]", "[[]]", "[['a','b'],['it\\'s']]", "[[\"a\"]]", "[['a']", "['a']"]),
    (
        "Array(Float64)",
        &["[0.1]", "[0.30000000000000004,1e22]", "[inf,nan]", "[1e400]", "[9007199254740993]"],
    ),
    ("Array(Float32)", &["[0.1]", "[1234567.75]", "[16777217]", "[1e39]"]),
    ("Array(Decimal(9, 2))", &["[1.14]", "[1.145]", "[9999999.99]", "[10000000]", "[-1]"]),
    ("Array(Int128)", &["[170141183460469231731687303715884105727]", "[-1]"]),
    ("Array(Bool)", &["[true,false]", "[1,0]", "[2]"]),
    ("Array(Date)", &["['2026-02-28']", "['2026-02-31']", "['1969-01-01']"]),
    (
        "Array(DateTime('UTC'))",
        &["['2026-12-23 13:45:30']", "['2026-12-23T13:45:30+02:00']", "['1969-01-01 00:00:00']"],
    ),
    ("Array(UUID)", &["['a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11']", "['x']"]),
    ("Array(IPv4)", &["['192.168.0.1']", "['192.168.0.256']"]),
    ("Array(Enum8('a' = 1))", &["['a']", "['b']"]),
    ("Array(LowCardinality(String))", &["['a','a']"]),
    (
        "Map(String, Int32)",
        &["{}", "{'k':1}", "{'k':1,'k':2}", "{\"k\": 1, \"l\": 2}", "{'k':3000000000}", "{k:1}"],
    ),
    ("Map(String, Array(Int8))", &["{'k':[1,2]}", "{'k':[300]}"]),
    ("Map(Int32, String)", &["{1:'a'}", "{\"1\":\"a\"}", "{3000000000:'a'}"]),
    ("Map(Date, Int8)", &["{'2026-02-28':1}", "{'2026-02-31':1}"]),
    ("Map(LowCardinality(String), UInt64)", &["{'k':18446744073709551615}"]),
    ("Tuple(Int8, String)", &["(1,'a')", "[1, \"a\"]", "(300,'a')", "(1)"]),
    ("Tuple(a Int8, b String)", &["(1,'a')", "{\"b\":\"x\",\"a\":1}", "{\"a\":1}", "(300,'a')"]),
    ("Tuple(a Int8, b Tuple(c Date, d Array(Int8)))", &["(1,('2026-02-28',[1]))", "(1,('2026-02-31',[1]))"]),
    ("Array(Tuple(a Int8, b String))", &["[(1,'a'),(2,'b')]", "[{\"a\":1,\"b\":\"x\"}]"]),
    ("Point", &["(1.5,2)", "(0.1,0.30000000000000004)", "(1)"]),
    ("Ring", &["[(0,0),(10,0),(10,10)]"]),
    ("Polygon", &["[[(0,0),(10,0),(10,10)]]"]),
    ("Array(JSON)", &["['{\"a\":1}']", "[{\"a\":1}]", "['{']"]),
];

/// What each of `values` of a type would be stored as, or that it wouldn't be kept. Then the
/// rows of the kept ones are imported, and are what was said, whether the column can be NULL or
/// not. The values that are said to stay without asking are among those the server says do.
async fn as_was_told(db: &mut Own, type_name: &str, values: &[&str]) {
    // Those that can't be are told of without asking, as before any import.
    let class = class(D, type_name);
    let values: Vec<&str> = values.iter().copied().filter(|v| misfit(D, &class, v).is_none()).collect();
    let numbered: Vec<(usize, &str)> = values.iter().copied().enumerate().collect();
    let made = Made::of(type_name);
    let server = db.session.driver();
    let there = changed_there(server, &made, &numbered).await;
    let there = there.unwrap_or_else(|f| panic!("{type_name}: {f:?}"));
    let quick: Vec<&str> = there
        .iter()
        .map(|&at| values[at])
        .filter(|v| !type_name.contains("Array(") && stays(type_name, v))
        .collect();
    assert!(quick.is_empty(), "{type_name} was sure of {quick:?}");
    assert_eq!(changed(server, type_name, &values).await.unwrap(), there, "{type_name}");

    let kept: Vec<&str> = numbered.iter().filter(|(at, _)| !there.contains(at)).map(|(_, v)| *v).collect();
    assert!(!kept.is_empty(), "{type_name}: none of {values:?}");
    let list = made.lists();
    let null = if list { type_name.to_owned() } else { format!("Nullable({type_name})") };
    db.run(&format!("CREATE TABLE made (n UInt32, v {type_name}, w {null}) ORDER BY n")).await;
    let rows_of: Vec<_> = kept.iter().enumerate().map(|(n, v)| some(&[&n.to_string(), v, v])).collect();
    let load = load(db, "made", &[("n", "UInt32"), ("v", type_name), ("w", &null)], rows_of);
    let done = bring(db, &load).await;
    assert_eq!(done.as_ref().ok(), Some(&(kept.len() as u64)), "{type_name}: {done:?} {kept:?}");
    let utc = if made.is_moment() { ", 'UTC'" } else { "" };
    let sql =
        format!("SELECT toString(v), toString(v{utc}), toString(w), toString(w{utc}) FROM made ORDER BY n");
    let got = db.run(&sql).await;
    for (row, written) in rows(&got).iter().zip(&kept) {
        for pair in row.chunks(2) {
            assert!(made.same(written, pair[0], pair[1]), "{type_name}: {written:?} came in as {pair:?}");
        }
    }
    db.run("DROP TABLE made SYNC").await;
}

#[tokio::test]
async fn a_value_is_stored_as_it_was_said_to_be() {
    let one = async |to: Address, part: usize| {
        let mut db = Own::new(&to, "as_told").await;
        for t in TYPES.iter().skip(part).step_by(4) {
            as_was_told(&mut db, t, VALUES).await;
        }
        for (t, values) in LISTS.iter().skip(part).step_by(4) {
            as_was_told(&mut db, t, values).await;
        }
        db.drop().await;
    };
    let all = servers().into_iter().flat_map(|to| (0..4).map(move |part| (to.clone(), part)));
    futures_util::future::join_all(all.map(|(to, part)| one(to, part))).await;
}

/// What ClickHouse would change without a word, and each is told of.
const CHANGED: &[(&str, &[&str])] = &[
    ("Int8", &["128", "300", "-129", "1.5"]),
    ("UInt8", &["256", "-1"]),
    ("UInt64", &["18446744073709551616"]),
    ("Int256", &["1.5"]),
    ("Float32", &["1e39"]),
    ("Float64", &["1e309"]),
    ("Decimal(9, 2)", &["1.145", "10000000", "0.001"]),
    ("Decimal(4, 4)", &["0.00001"]),
    ("FixedString(3)", &["abcd", "éé"]),
    ("Date", &["2026-02-31", "1969-12-31", "2149-06-07", "1900-01-01"]),
    ("Date32", &["2026-02-31"]),
    (
        "DateTime('UTC')",
        &["2026-02-31 10:00:00", "1969-12-31 23:59:59", "2106-02-07 06:28:16", "2026-12-23 13:45:30.5"],
    ),
    ("DateTime('Europe/Berlin')", &["2026-03-29 02:30:00"]),
    ("DateTime64(3, 'UTC')", &["2026-12-23 13:45:30.1234"]),
    ("Time", &["1000:00:00", "12:34:56.5"]),
    ("Enum8('a' = 1)", &["1"]),
    // The first of them was passed over when it was empty, until 29 Dec 2026.
    ("IPv4", &["", "192.168.0.256"]),
    ("Array(Int8)", &["[1,300]", "[1,NULL]", "[1.5]"]),
    ("Array(Date)", &["['2026-02-31']"]),
    ("Array(Decimal(9, 2))", &["[1.145]"]),
    ("Map(String, Int8)", &["{'a':300}"]),
    ("Tuple(a Int8, b Date)", &["(1,'2026-02-31')", "(300,'2026-02-28')"]),
    ("Array(Enum8('a' = 1))", &["['b']"]),
];

/// And what isn't, however it's written.
const KEPT: &[(&str, &[&str])] = &[
    ("Int8", &["127", "-128", "+5", " 5", "007", "0"]),
    ("Int256", &["57896044618658097711785492504343953926634992332820282019728792003956564819967"]),
    ("Float64", &["0.30000000000000004", "1e22", "5e-324", "9007199254740993"]),
    ("Float32", &["1234567.75", "0.1", "3.4028235e38"]),
    ("Decimal(9, 2)", &["1.14", "1.140", "9999999.99", "-0.01", "5"]),
    ("Bool", &["true", "false", "1", "0"]),
    ("String", &["", " ", "\\N", "a\nb", "it's", "NULL"]),
    ("FixedString(3)", &["abc", "a", "é"]),
    ("Date", &["2026-02-28", "1970-01-01", "2149-06-06"]),
    ("Date32", &["1900-01-01", "2299-12-31"]),
    (
        "DateTime('UTC')",
        &["2026-12-23 13:45:30", "2026-12-23T13:45:30Z", "2026-12-23T13:45:30+02:00", "2026-12-23"],
    ),
    (
        "DateTime('Europe/Berlin')",
        &["2026-12-23 13:45:30", "2026-10-25T02:30:00+01:00", "2026-10-25T02:30:00+02:00"],
    ),
    ("DateTime64(3, 'UTC')", &["2026-12-23 13:45:30.123", "2026-12-23T13:45:30.5+05:30"]),
    ("UUID", &["A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11"]),
    ("IPv4", &["192.168.0.1"]),
    ("IPv6", &["::1", "2001:db8:0:0:0:0:0:1", "192.168.0.1"]),
    ("Enum8('a' = 1, '1' = 2)", &["a", "1"]),
    ("Array(Int8)", &["[]", "[1, 2]", "[-128,127]"]),
    ("Array(Nullable(Int8))", &["[1,NULL]"]),
    ("Array(Float64)", &["[0.30000000000000004,1e22]"]),
    ("Map(String, Int8)", &["{}", "{'a':1}", "{\"a\": 1}"]),
    ("Map(Int32, String)", &["{1:'a'}"]),
    ("Tuple(a Int8, b Date)", &["(1,'2026-02-28')", "{\"b\":\"2026-02-28\",\"a\":1}"]),
    ("JSON", &["{\"a\": 1}", "{}"]),
];

#[tokio::test]
async fn what_the_server_would_change_is_told_and_nothing_else_is() {
    for to in servers() {
        let session = session(&to).await;
        for (kept, all) in [(true, KEPT), (false, CHANGED)] {
            for (t, values) in all {
                let class = class(D, t);
                let changed = changed(session.driver(), t, values).await;
                let changed = changed.unwrap_or_else(|f| panic!("{t} {values:?}: {f:?}"));
                for (at, value) in values.iter().enumerate() {
                    let fits = misfit(D, &class, value).is_none() && !changed.contains(&at);
                    assert_eq!(fits, kept, "{}: {value:?} in {t}", to.port);
                }
            }
        }
        // 26.3 has no days after 2299, where 26.12 has.
        let mut tab = session.console().await.unwrap();
        for (t, value) in [("Date32", "9999-12-31"), ("DateTime64(3, 'UTC')", "2300-01-01 00:00:00.000")] {
            let there =
                run(&mut tab, &format!("SELECT toString(CAST('{value}', '{}'))", t.replace('\'', "''")))
                    .await;
            let changed = changed(session.driver(), t, &[value]).await.unwrap();
            assert_eq!(changed.is_empty(), rows(&there)[0][0] == value, "{}: {value} in {t}", to.port);
        }
        tab.discard();
        session.close().await;
    }
}

/// More rows than the server makes one block of by itself, the last of them one it won't have.
#[tokio::test]
async fn all_of_a_large_file_goes_in_or_none_of_it() {
    const MANY: usize = 1_200_000;
    for to in servers() {
        let mut db = Own::new(&to, "large").await;
        db.run(
            "CREATE TABLE t (n UInt32, CONSTRAINT small CHECK n < 1199999) PARTITION BY n % 20 ORDER BY n",
        )
        .await;
        let rows = (0..MANY).map(|n| vec![Some(n.to_string())]).collect();
        let mut load = load(&db, "t", &[("n", "UInt32")], rows);
        let refused = bring(&db, &load).await.unwrap_err();
        assert_eq!((refused.row, refused.left), (Some(MANY as u64 + 1), Left::Nothing), "{refused:?}");
        assert!(refused.message.contains("small") && !refused.message.contains(" at row "), "{refused:?}");
        assert_eq!(db.count("t").await, 0);

        load.rows.pop();
        let told = AtomicU64::new(0);
        let go = AtomicBool::new(false);
        let done = write(&db.session, &load, &go, |n| {
            assert!(told.swap(n, Ordering::SeqCst) <= n, "it went back to {n}");
        });
        assert_eq!(done.await.unwrap(), MANY as u64 - 1);
        assert_eq!(told.load(Ordering::SeqCst), MANY as u64 - 1);
        assert_eq!(db.one("SELECT (count(), sum(n)) FROM t").await, "(1199999,719998200001)");
        db.drop().await;
    }
}

/// The same file twice is twice its rows, and a table that keeps one of each does so itself.
#[tokio::test]
async fn a_file_imported_twice_is_there_twice() {
    for to in servers() {
        let mut db = Own::new(&to, "twice").await;
        db.run("CREATE TABLE t (n UInt32) ORDER BY n SETTINGS non_replicated_deduplication_window = 100")
            .await;
        let load = load(&db, "t", &[("n", "UInt32")], vec![some(&["1"]), some(&["2"])]);
        for there in [2, 4] {
            bring(&db, &load).await.unwrap();
            assert_eq!(db.count("t").await, there);
        }
        db.drop().await;
    }
}

/// What a file leaves out, or has nothing for.
#[tokio::test]
async fn an_empty_cell_is_null_and_a_column_left_out_has_its_default() {
    for to in servers() {
        let mut db = Own::new(&to, "left_out").await;
        db.run(
            "CREATE TABLE t (n UInt32, a Nullable(Int8), b Nullable(String), c LowCardinality(Nullable(String)), \
             d Int8 DEFAULT 7, e Int8, f UInt32 MATERIALIZED n * 2, g UInt32 ALIAS n * 3) ORDER BY n",
        )
        .await;
        let columns = [
            ("n", "UInt32"),
            ("a", "Nullable(Int8)"),
            ("b", "Nullable(String)"),
            ("c", "LowCardinality(Nullable(String))"),
        ];
        let empty = vec![Some("2".to_owned()), None, None, None];
        let rows_of = vec![some(&["1", "5", "", "x"]), empty];
        bring(&db, &load(&db, "t", &columns, rows_of)).await.unwrap();
        let got = db.run("SELECT n, a, b, c, d, e, f, g FROM t ORDER BY n").await;
        assert_eq!(
            rows(&got),
            [["1", "5", "", "x", "7", "0", "2", "3"], ["2", "∅", "∅", "∅", "7", "0", "4", "6"]]
        );

        // Nothing, for one that has to have something, isn't made a 0.
        let none = load(&db, "t", &[("n", "UInt32")], vec![some(&["3"]), vec![None]]);
        let refused = bring(&db, &none).await.unwrap_err();
        assert_eq!((refused.row, refused.left), (Some(3), Left::Nothing), "{refused:?}");
        assert_eq!(db.count("t").await, 2);
        db.drop().await;
    }
}

/// The one time there are rows after an error, and it says there are.
#[tokio::test]
async fn a_view_that_fails_after_the_rows_are_in_says_they_are() {
    for to in servers() {
        let mut db = Own::new(&to, "view").await;
        db.run("CREATE TABLE t (n UInt32) ORDER BY n").await;
        db.run("CREATE TABLE sums (n UInt32) ORDER BY n").await;
        db.run("CREATE MATERIALIZED VIEW seen TO sums AS SELECT throwIf(n = 2, 'not two') + n AS n FROM t")
            .await;
        let load = load(&db, "t", &[("n", "UInt32")], vec![some(&["1"]), some(&["2"])]);
        let refused = bring(&db, &load).await.unwrap_err();
        assert_eq!((refused.row, refused.left, refused.stopped), (None, Left::Rows, false), "{refused:?}");
        assert!(refused.message.contains("seen") && refused.message.contains("not two"), "{refused:?}");
        assert_eq!(db.count("t").await, 2);
        db.drop().await;
    }
}

/// One that only passes its rows on can't promise that none are kept. The rows are there once it
/// says they are, as they're not when it's left to pass them on later.
#[tokio::test]
async fn a_table_that_passes_its_rows_on_says_some_may_be_there() {
    for to in servers() {
        let mut db = Own::new(&to, "passed_on").await;
        db.run("CREATE TABLE kept (n UInt32, CONSTRAINT small CHECK n < 5) ORDER BY n").await;
        db.run("CREATE TABLE over (n UInt32) ENGINE = Distributed('default', currentDatabase(), 'kept')")
            .await;
        db.run("CREATE TABLE held (n UInt32) ENGINE = Memory").await;
        let columns = [("n", "UInt32")];
        for table in ["kept", "over", "held"] {
            let fine = load(&db, table, &columns, vec![some(&["1"]), some(&["2"])]);
            assert_eq!(bring(&db, &fine).await, Ok(2), "{table}");
        }
        assert_eq!((db.count("kept").await, db.count("held").await), (4, 2));
        for (table, left) in [("kept", Left::Nothing), ("over", Left::SomeRows)] {
            let bad = load(&db, table, &columns, vec![some(&["3"]), some(&["9"])]);
            let refused = bring(&db, &bad).await.unwrap_err();
            assert_eq!((refused.left, refused.stopped), (left, false), "{table}: {refused:?}");
        }
        assert_eq!(db.count("kept").await, 4);
        db.drop().await;
    }
}

/// A table that's gone by the time there are rows for it, or a login that mayn't: the server says
/// so before it has read them all, and it's what's said here too.
#[tokio::test]
async fn why_it_s_refused_is_heard_through_all_that_s_still_being_sent() {
    for to in servers() {
        let mut db = Own::new(&to, "early").await;
        let long = "x".repeat(1000);
        let rows = (0..40_000).map(|n| some(&[&n.to_string(), &long])).collect();
        let columns = [("n", "UInt32"), ("s", "String")];
        let mut load = load(&db, "gone", &columns, rows);
        for _ in 0..3 {
            let refused = bring(&db, &load).await.unwrap_err();
            assert!(refused.message.contains("gone"), "{refused:?}");
            assert_eq!((refused.row, refused.left), (None, Left::Nothing), "{refused:?}");
        }
        // Too many partitions for one INSERT, which it knows once it has them all.
        db.run("CREATE TABLE t (n UInt32, s String) PARTITION BY n ORDER BY n").await;
        load.table = db.at("t");
        load.rows.truncate(150);
        let refused = bring(&db, &load).await.unwrap_err();
        assert!(refused.message.contains("artitions"), "{refused:?}");
        assert_eq!((refused.left, db.count("t").await), (Left::Nothing, 0), "{refused:?}");
        db.drop().await;
    }
}

/// Stop, while it's still sending, once the server has it all, and before it starts.
#[tokio::test]
async fn a_stop_leaves_nothing_behind() {
    for to in servers() {
        let mut db = Own::new(&to, "stopped").await;
        db.run("CREATE TABLE t (n UInt32, s String) ORDER BY n").await;
        let columns = [("n", "UInt32"), ("s", "String")];
        let long = "x".repeat(1000);
        let large = (0..100_000).map(|n| some(&[&n.to_string(), &long])).collect();
        let large = load(&db, "t", &columns, large);
        let stop = AtomicBool::new(false);
        let last = AtomicU64::new(0);
        let refused = write(&db.session, &large, &stop, |n| {
            last.store(n, Ordering::SeqCst);
            stop.store(n > 0, Ordering::SeqCst);
        });
        let refused = refused.await.unwrap_err();
        let last = last.load(Ordering::SeqCst);
        assert!(last > 0 && last < 100_000, "stopped at {last}");
        assert_eq!((refused.stopped, refused.left), (true, Left::Nothing), "{refused:?}");

        // A row at a time, which the server takes 3 seconds over.
        db.run(
            "CREATE TABLE slow (n UInt32, s String, CONSTRAINT slow CHECK sleepEachRow(0.05) = 0) ORDER BY n",
        )
        .await;
        let few = (0..55).map(|n| some(&[&n.to_string(), "x"])).collect();
        let few = load(&db, "slow", &columns, few);
        let began = Instant::now();
        let stop = AtomicBool::new(false);
        let refused =
            write(&db.session, &few, &stop, |n| stop.store(n == 55, Ordering::SeqCst)).await.unwrap_err();
        assert_eq!((refused.stopped, refused.left), (true, Left::Nothing), "{refused:?}");
        assert!(began.elapsed() < Duration::from_secs(8), "{:?}", began.elapsed());

        let stop = AtomicBool::new(true);
        let refused = write(&db.session, &few, &stop, |_| {}).await.unwrap_err();
        assert_eq!((refused.stopped, refused.left), (true, Left::Nothing), "{refused:?}");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!((db.count("t").await, db.count("slow").await), (0, 0));
        db.drop().await;
    }
}

/// Let go of halfway, as when the window's closed, it's stopped and leaves nothing.
#[tokio::test]
async fn one_that_s_let_go_of_leaves_nothing_either() {
    for to in servers() {
        let mut db = Own::new(&to, "let_go").await;
        db.run("CREATE TABLE slow (n UInt32, CONSTRAINT slow CHECK sleepEachRow(0.05) = 0) ORDER BY n").await;
        let few = load(&db, "slow", &[("n", "UInt32")], (0..55).map(|n| some(&[&n.to_string()])).collect());
        let let_go = tokio::time::timeout(Duration::from_millis(500), bring(&db, &few)).await;
        assert!(let_go.is_err(), "{let_go:?}");
        let running = format!(
            "SELECT count() FROM system.processes WHERE query LIKE 'INSERT INTO%' AND current_database = '{}'",
            db.to.database
        );
        let began = Instant::now();
        while db.one(&running).await != "0" {
            assert!(began.elapsed() < Duration::from_secs(10), "still running");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(db.count("slow").await, 0);
        db.drop().await;
    }
}

/// Names that need quotes, and every byte a value can have.
#[tokio::test]
async fn odd_names_and_long_values_go_in_as_they_are() {
    for to in servers() {
        let mut db = Own::new(&to, "odd").await;
        let (table, column) = ("it's `a` \\ \"table\"", "n'\\ `m`, \"x\"");
        db.run(&format!("CREATE TABLE {} ({} String) ORDER BY tuple()", D.quote(table), D.quote(column)))
            .await;
        let all: String = (1..=0x2FF).filter_map(char::from_u32).chain(['\u{0}', '😀']).collect();
        let (long, values) = ("é".repeat(1_500_000), [all.as_str(), "", "'; DROP TABLE x; --", "\\N"]);
        let rows_of = values.iter().copied().chain([long.as_str()]).map(|v| some(&[v])).collect();
        let load = load(&db, table, &[(column, "String")], rows_of);
        assert!(insert_sql(&load).starts_with("INSERT INTO "));
        assert_eq!(bring(&db, &load).await.unwrap(), 5);
        let sql = format!("SELECT {} FROM {}", D.quote(column), D.quote(table));
        let got = db.run(&sql).await;
        let mut found: Vec<&str> = rows(&got).iter().map(|row| row[0]).collect();
        found.sort_by_key(|v| values.iter().position(|w| w == v).unwrap_or(9));
        assert_eq!(&found[..4], &values[..]);
        assert!(found[4] == long, "{} long", found[4].len());
        db.drop().await;
    }
}
