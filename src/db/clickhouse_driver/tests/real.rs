//! On real servers, the newest and the oldest OttoSQL works with: see [`super`] for how
//! they're named. Each test makes tables and logins of its own names, and drops them.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;

use super::super::said::{Said, Trouble};
use super::super::server::{May, Server};
use super::*;
use crate::db::stop::{STOPPED, Stop};
use crate::db::{NOT_CONFIRMED, ONLY_READS};

/// Where each is, or none when they aren't named.
pub(super) fn servers() -> Vec<Address> {
    let named = ["OTTOSQL_TEST_CLICKHOUSE", "OTTOSQL_TEST_CLICKHOUSE_OLDEST"];
    let found: Vec<_> =
        named.iter().filter_map(|name| std::env::var(name).ok()).map(|spec| read(&spec)).collect();
    if found.is_empty() {
        eprintln!("OTTOSQL_TEST_CLICKHOUSE not set; skipping");
    }
    found
}

/// `user:password@host:port/database`
pub(super) fn read(spec: &str) -> Address {
    let whole = || {
        let (who, place) = spec.rsplit_once('@')?;
        let ((user, password), (place, database)) = (who.split_once(':')?, place.split_once('/')?);
        let (host, port) = place.rsplit_once(':')?;
        Some(Address {
            host: host.to_owned(),
            user: user.to_owned(),
            password: password.to_owned(),
            database: database.to_owned(),
            ..address(port.parse().ok()?)
        })
    };
    // Without saying what it is instead: there's a password in it.
    whole().expect("a server is named as user:password@host:port/database")
}

pub(super) fn own(name: &str) -> String {
    format!("{name}_{}", uuid::Uuid::new_v4().simple())
}

async fn get(server: &Server, sql: &str) -> Outcome {
    server.ask(sql, None, None).await.unwrap_or_else(|e| panic!("{sql}: {e:?}"))
}

/// The one value `sql` gives.
async fn one(server: &Server, sql: &str) -> String {
    let got = get(server, sql).await;
    assert_eq!((got.rows.len(), got.columns.len()), (1, 1), "{sql}");
    rows(&got)[0][0].to_owned()
}

async fn fails(server: &Server, sql: &str) -> Said {
    match server.ask(sql, None, None).await {
        Err(Trouble::Said(said)) => said,
        other => panic!("{sql}: {other:?}"),
    }
}

#[tokio::test]
async fn it_connects_and_knows_what_it_connected_to() {
    for to in servers() {
        let server = open(to.clone()).await.unwrap();
        let login = server.login();
        assert!(login.version.starts_with("26."), "{login:?}");
        assert_eq!((login.database.as_str(), login.may), ("dbsql_test", May::Change));
        assert!(server.reaches().await);
        let elsewhere = open(Address { database: String::new(), ..to.clone() }).await.unwrap();
        assert_eq!(elsewhere.login().database, "default");

        // What can be wrong with an address, and what's said of it.
        let (message, hint) = refused(Address { password: "wrong".to_owned(), ..to.clone() }).await;
        assert!(message.starts_with("root: Authentication failed: password is incorrect"), "{message}");
        assert_eq!(hint, "Check the user name and password.");
        let (message, hint) = refused(Address { database: "nope".to_owned(), ..to.clone() }).await;
        assert!(message.starts_with("Database nope does not exist"), "{message}");
        assert_eq!(hint, "Check the database name, or leave it empty to use the server's default.");
        let (message, _) = refused(Address { host: "no-such-host.invalid".to_owned(), ..to.clone() }).await;
        assert_eq!(message, "Couldn't resolve host “no-such-host.invalid”");
    }
}

/// Each kind of value, as ClickHouse prints it.
#[tokio::test]
async fn values_are_shown_as_clickhouse_prints_them() {
    const SHOWN: &[(&str, &str, &str)] = &[
        ("18446744073709551615", "UInt64", "18446744073709551615"),
        (
            "toInt256('-57896044618658097711785492504343953926634992332820282019728792003956564819968')",
            "Int256",
            "-57896044618658097711785492504343953926634992332820282019728792003956564819968",
        ),
        ("0.1::Float64", "Float64", "0.1"),
        ("nan", "Float64", "nan"),
        ("toDecimal64('1.50', 2)", "Decimal(18, 2)", "1.5"),
        ("true", "Bool", "true"),
        ("toDate32('1900-01-01')", "Date32", "1900-01-01"),
        (
            "toDateTime64('2026-12-29 01:02:03.456', 3, 'UTC')",
            "DateTime64(3, 'UTC')",
            "2026-12-29 01:02:03.456",
        ),
        ("NULL::Nullable(String)", "Nullable(String)", "∅"),
        ("''", "String", ""),
        ("'\\\\N'", "String", "\\N"),
        ("'a\\tb\\nc\\rd\\\\e\\'f\"g\\0h'", "String", "a\tb\nc\rd\\e'f\"g\0h"),
        ("'zoë 🦆'", "String", "zoë 🦆"),
        ("unhex('FF00C3A9FE')", "String", "\\xFF\0é\\xFE"),
        ("'x\\ty\\''::LowCardinality(Nullable(String))", "LowCardinality(Nullable(String))", "x\ty'"),
        ("toFixedString('ab', 4)", "FixedString(4)", "ab\0\0"),
        ("['a\\tb', 'it\\'s', '\\\\']", "Array(String)", "['a\\tb','it\\'s','\\\\']"),
        ("[NULL, 'NULL']", "Array(Nullable(String))", "[NULL,'NULL']"),
        ("[]::Array(UInt8)", "Array(UInt8)", "[]"),
        ("('x\\ty', 1)", "Tuple(String, UInt8)", "('x\\ty',1)"),
        ("map('k\\n', 'v\\'')", "Map(String, String)", "{'k\\n':'v\\''}"),
        ("'{\"a\":\"it\\'s\\\\ttab\"}'::JSON", "JSON", "{\"a\":\"it's\\ttab\"}"),
        ("'x\\ty\\'z'::Variant(String, UInt8)", "Variant(String, UInt8)", "x\ty'z"),
        ("['x\\ty\\'z']::Variant(Array(String), UInt8)", "Variant(Array(String), UInt8)", "['x\\ty\\'z']"),
        ("'x\\ty\\'z'::Dynamic", "Dynamic", "x\ty'z"),
        ("['x\\ty\\'z']::Dynamic", "Dynamic", "['x\\ty\\'z']"),
        ("CAST('a\\'b\\tc', 'Enum8(\\'a\\\\\\'b\\\\tc\\' = 1)')", "Enum8('a\\'b\\tc' = 1)", "a'b\tc"),
        ("toUUID('61f0c404-5cb3-11e7-907b-a6006ad3dba0')", "UUID", "61f0c404-5cb3-11e7-907b-a6006ad3dba0"),
        ("toIPv6('::1')", "IPv6", "::1"),
        ("INTERVAL 1 DAY", "IntervalDay", "1"),
    ];
    for to in servers() {
        let server = open(to).await.unwrap();
        // Together, so that one can't take a neighbour's place, and each alone.
        let all: Vec<_> =
            SHOWN.iter().enumerate().map(|(n, (sql, _, _))| format!("{sql} AS `c\t{n}`")).collect();
        let got = get(&server, &format!("SELECT {}", all.join(", "))).await;
        for (n, (sql, kind, shown)) in SHOWN.iter().enumerate() {
            assert_eq!(got.columns[n], format!("c\t{n}"));
            assert_eq!(got.types[n], *kind, "{sql}");
            assert_eq!(rows(&got)[0][n], *shown, "{sql}");
            assert_eq!(one(&server, &format!("SELECT {sql}")).await, *shown, "{sql} alone");
        }
    }
}

/// Everything a table can hold comes back as it went in, through its own SQL.
#[tokio::test]
async fn every_byte_comes_back() {
    for to in servers() {
        let server = open(to).await.unwrap();
        let bytes =
            get(&server, "SELECT number, char(number), hex(char(number)) FROM numbers(256) ORDER BY number")
                .await;
        assert_eq!(bytes.rows.len(), 256);
        for (n, row) in rows(&bytes).iter().enumerate() {
            let shown = match n {
                0..128 => char::from(n as u8).to_string(),
                _ => format!("\\x{n:02X}"),
            };
            assert_eq!(row[1..], [shown, format!("{n:02X}")]);
        }
        let many = get(&server, "SELECT number, repeat('é\t', number % 50) FROM numbers(300000)").await;
        assert_eq!(many.total, 300_000);
        for (n, row) in many.rows.iter().enumerate() {
            let (id, text) = (row[0].as_deref().unwrap(), row[1].as_deref().unwrap());
            assert!(id.parse() == Ok(n) && text.len() == n % 50 * 3, "row {n}: {row:?}");
        }
        let some = server.ask("SELECT number FROM numbers(300000)", Some(10), None).await.unwrap();
        assert_eq!((some.rows.len(), some.total), (10, 300_000));
        let long = one(&server, "SELECT repeat('ab\\nab\\nab\\nab\\nab\\n', 1000000)").await;
        assert_eq!(long.len(), 15_000_000);
        assert!(long.ends_with("ab\nab\n"));
    }
}

#[tokio::test]
async fn one_text_column_keeps_its_empty_rows_and_totals_stay_apart() {
    for to in servers() {
        let server = open(to).await.unwrap();
        let got = get(&server, "SELECT if(number % 2, '', 'x') AS a FROM numbers(5)").await;
        assert_eq!(rows(&got), [["x"], [""], ["x"], [""], ["x"]]);
        assert!(got.more.is_empty());

        let sql = "SELECT if(number % 2, '', 'x') AS a FROM numbers(5) GROUP BY a WITH TOTALS ORDER BY a";
        let got = get(&server, sql).await;
        assert_eq!(rows(&got), [[""], ["x"]]);
        assert_eq!(rows(&got.more[0]), [[""]]);

        let sql = "SELECT number % 2 AS a, count() FROM numbers(5) GROUP BY a WITH TOTALS ORDER BY a";
        let got = get(&server, sql).await;
        assert_eq!((rows(&got), got.total), (vec![vec!["0", "3"], vec!["1", "2"]], 2));
        assert_eq!((rows(&got.more[0]), got.more[0].total), (vec![vec!["0", "5"]], 1));
        assert_eq!(got.more[0].columns, ["a", "count()"]);

        let got = get(&server, "SELECT number FROM numbers(5) SETTINGS extremes = 1").await;
        assert_eq!((got.total, rows(&got.more[0])), (5, vec![vec!["0"], vec!["4"]]));
        let none = get(&server, "SELECT name, engine FROM system.tables WHERE 0").await;
        assert_eq!((none.columns.len(), none.total, none.more.len()), (2, 0, 0));
    }
}

#[tokio::test]
async fn a_format_asked_for_in_the_sql_is_given_as_it_is() {
    for to in servers() {
        let server = open(to).await.unwrap();
        let got = get(&server, "SELECT number AS n, 'a\\tb' AS s FROM numbers(2) FORMAT JSONEachRow").await;
        assert_eq!(got.columns, ["JSONEachRow"]);
        assert_eq!(rows(&got), [[r#"{"n":0,"s":"a\tb"}"#], [r#"{"n":1,"s":"a\tb"}"#]]);
        let got = get(&server, "SELECT 1, NULL FORMAT Values").await;
        assert_eq!(rows(&got), [["(1,NULL)"]], "its one line has no end");
        let got = get(&server, "SELECT 1 FORMAT Null").await;
        assert_eq!((got.columns.len(), got.rows.len()), (0, 0));
        for format in ["JSON", "Pretty", "Parquet", "Native", "CSV"] {
            let late = "SELECT throwIf(number = 1000000, 'oh no') FROM numbers(3000000) FORMAT";
            assert!(
                fails(&server, &format!("{late} {format}")).await.message.starts_with("oh no"),
                "{format}"
            );
            assert!(get(&server, &format!("SELECT 1 AS a FORMAT {format}")).await.total > 0, "{format}");
        }
    }
}

#[tokio::test]
async fn an_error_says_what_and_where() {
    for to in servers() {
        let server = open(to).await.unwrap();
        // In bytes, so past an accent.
        let said = fails(&server, "SELECT 'é',\n  1 FORM x y").await;
        assert_eq!((said.name.as_str(), said.position), ("SYNTAX_ERROR", Some(22)), "{said:?}");
        assert!(said.message.starts_with("Syntax error: failed at position 23 (x)"), "{said:?}");
        assert!(!said.message.contains("Expected one of") && said.fixable(), "{said:?}");
        let cut = "SELECT (1 ";
        let said = fails(&server, cut).await;
        assert!(said.position.is_some_and(|at| at <= cut.len()), "{said:?}");

        let said = fails(&server, "SELECT foo FROM system.one").await;
        assert_eq!(said.message, "Unknown expression identifier `foo`.");
        assert!(said.fixable() && said.position.is_none());
        assert!(fails(&server, "SELECT * FROM nope").await.fixable());
        assert!(!fails(&server, "SELECT throwIf(1, 'oh no')").await.fixable());
        assert_eq!(fails(&server, "").await.message, "Empty query.");
        assert!(
            fails(&server, "SELECT 1; SELECT 2").await.message.contains("Multi-statements are not allowed")
        );

        // After more rows than are kept, and with none kept.
        for keep in [Some(10), Some(0), None] {
            let sql = "SELECT throwIf(number = 2000000, 'oh no'), number FROM numbers(4000000)";
            let Err(Trouble::Said(said)) = server.ask(sql, keep, None).await else {
                panic!("it's no answer")
            };
            assert_eq!(
                (said.message.as_str(), said.name.as_str()),
                ("oh no.", "FUNCTION_THROW_IF_VALUE_IS_NON_ZERO")
            );
        }
        assert_eq!(one(&server, "SELECT 1").await, "1", "and the next is asked as ever");
    }
}

/// The server's log of queries has the errors of those that failed, at the end of its rows.
#[tokio::test]
async fn the_log_of_failed_queries_can_be_read() {
    for to in servers() {
        let server = open(to).await.unwrap();
        let mark = own("mark");
        fails(&server, &format!("SELECT throwIf(1, '{mark}')")).await;
        get(&server, "SYSTEM FLUSH LOGS").await;
        let log = format!(
            "SELECT type, exception FROM system.query_log WHERE exception LIKE '%{mark}%' AND query NOT LIKE '%query_log%'"
        );
        let got = get(&server, &log).await;
        assert!(got.total >= 1);
        for row in rows(&got) {
            assert!(row[1].starts_with("Code: 395. DB::Exception:") && row[1].contains(&mark), "{row:?}");
        }
    }
}

#[tokio::test]
async fn changes_are_made_and_counted() {
    for to in servers() {
        let server = open(to).await.unwrap();
        let t = own("counted");
        let made = get(&server, &format!("CREATE TABLE {t} (id UInt32, s String) ORDER BY id")).await;
        assert_eq!((made.columns.len(), made.affected), (0, 0));
        // The rows of one can come with it, after the SQL or in it.
        assert_eq!(
            get(&server, &format!("INSERT INTO {t} VALUES (1, 'a;b'), (2, 'it''s')")).await.affected,
            2
        );
        assert_eq!(get(&server, &format!("INSERT INTO {t} FORMAT CSV\n3,\"c\nd\"\n")).await.affected, 1);
        assert_eq!(
            get(&server, &format!("INSERT INTO {t} SELECT number, '' FROM numbers(10, 5)")).await.affected,
            5
        );
        let got = get(&server, &format!("SELECT id, s FROM {t} WHERE id < 10 ORDER BY id")).await;
        assert_eq!(rows(&got), [["1", "a;b"], ["2", "it's"], ["3", "c\nd"]]);
        assert_eq!(got.affected, 0);
        // Late in an INSERT, with nothing of the answer sent.
        let sql =
            format!("INSERT INTO {t} SELECT throwIf(number = 2000000, 'oh no'), '' FROM numbers(4000000)");
        assert_eq!(fails(&server, &sql).await.message, "oh no.");
        get(&server, &format!("DROP TABLE {t}")).await;
    }
}

/// A number's text is read as the number nearest to it, typed or looked for. The oldest's own
/// quick way is one step off for 1.14.
#[tokio::test]
async fn numbers_are_read_exactly() {
    for to in servers() {
        let server = open(to).await.unwrap();
        let t = own("exact");
        get(&server, &format!("CREATE TABLE {t} (n UInt32, d Float64, f Float32) ORDER BY n")).await;
        // Worked out by the server, so no text was read.
        get(
            &server,
            &format!("INSERT INTO {t} SELECT number, number / 100, number / 100 FROM numbers(2000)"),
        )
        .await;
        let off = format!(
            "SELECT countIf(CAST(toString(d) AS Float64) != d) + countIf(CAST(toString(f) AS Float32) != f) \
             FROM {t}"
        );
        assert_eq!(one(&server, &off).await, "0");
        // As the app writes them: in quotes 26.3 reads one its quick way whatever it's told.
        for found in ["d = 1.14", "f = CAST(1.18 AS FLOAT)", "d = CAST('1.14' AS Float64)"] {
            let count = format!("SELECT count() FROM {t} WHERE {found}");
            assert_eq!(one(&server, &count).await, "1", "{found}");
        }
        // In quotes, as a file of rows has them: bare, 26.3 reads these its quick way as well.
        let typed: Vec<String> = (0..2000)
            .map(|n| format!("({}, '{}', '{}')", n + 2000, f64::from(n) / 100.0, n as f32 / 100.0))
            .collect();
        get(&server, &format!("INSERT INTO {t} VALUES {}", typed.join(", "))).await;
        let same = format!("SELECT count(), uniqExact(d), uniqExact(f) FROM {t}");
        assert_eq!(rows(&get(&server, &same).await), [["4000", "2000", "2000"]]);
        get(&server, &format!("DROP TABLE {t}")).await;
    }
}

/// Any name and password, whatever's in it, goes as it is.
#[tokio::test]
async fn odd_names_and_passwords_work() {
    for to in servers() {
        let root = open(to.clone()).await.unwrap();
        for password in ["p'a\"s s\\w%20&=+ö🦆", " lead and trail ", ""] {
            let user = format!("zoë's \\ {}", own("login"));
            let text = |s: &str| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"));
            let name = format!("`{}`", user.replace('\\', "\\\\"));
            get(&root, &format!("CREATE USER {name} IDENTIFIED WITH sha256_password BY {}", text(password)))
                .await;
            let as_them = Address {
                user: user.clone(),
                password: password.to_owned(),
                database: String::new(),
                ..to.clone()
            };
            let opened = open(as_them).await;
            // A header can't begin or end with a space: what comes is another password.
            match password.trim() == password {
                true => assert_eq!(one(&opened.unwrap(), "SELECT currentUser()").await, user),
                false => assert!(opened.is_err_and(|f| f.message.contains("Authentication failed"))),
            }
            get(&root, &format!("DROP USER {name}")).await;
        }
        let database = own("odd é&=%/ `name");
        let quoted = format!("`{}`", database.replace('`', "\\`"));
        get(&root, &format!("CREATE DATABASE {quoted}")).await;
        let there = open(Address { database: database.clone(), ..to.clone() }).await.unwrap();
        assert_eq!(there.login().database, database);
        get(&root, &format!("DROP DATABASE {quoted}")).await;
    }
}

#[tokio::test]
async fn many_can_be_asked_at_once() {
    for to in servers() {
        let server = open(to).await.unwrap();
        let asked = (0..30).map(|n| {
            let server = server.clone();
            async move { (n, one(&server, &format!("SELECT {n} + sleep(0.1)")).await) }
        });
        for (n, got) in futures_util::future::join_all(asked).await {
            assert_eq!(got, n.to_string());
        }
    }
}

// ---- TLS ------------------------------------------------------------------------------

/// What's said of TLS with a port that has none. The server takes the greeting for a question, and
/// nearly always refuses it at once. Its bytes are random though, and about one in 100 looks enough
/// like a question for the server to wait for the rest (31 Dec 2026): another is sent then.
async fn refused_for_tls(to: &Address, trusts: &RootCertStore) -> Failure {
    let mut tries = 0;
    loop {
        tries += 1;
        let to = Address { tls: Tls::On, ..to.clone() };
        let failure = Server::open(to, trusts.clone()).await.err().unwrap();
        if tries == 3 || !failure.message.starts_with("No response from ") {
            return failure;
        }
    }
}

#[tokio::test]
async fn it_connects_with_tls_and_says_what_s_wrong_when_it_can_t() {
    let Some(folder) = std::env::var_os("OTTOSQL_TEST_CLICKHOUSE_TLS").map(PathBuf::from) else {
        return eprintln!("OTTOSQL_TEST_CLICKHOUSE_TLS not set; skipping");
    };
    let mut trusts = RootCertStore::empty();
    trusts.add(CertificateDer::from_pem_file(folder.join("ca.crt")).unwrap()).unwrap();
    for to in servers() {
        let clear = Address { host: "localhost".to_owned(), ..to.clone() };
        let secure = Address { tls: Tls::On, port: to.port + 320, ..clear.clone() };
        let at = |a: &Address| format!("localhost:{}", a.port);
        let server = Server::open(secure.clone(), trusts.clone()).await.unwrap();
        assert_eq!(one(&server, "SELECT 1").await, "1");
        assert!(server.reaches().await);
        let unchecked = open(Address { tls: Tls::Unchecked, ..secure.clone() }).await.unwrap();
        assert_eq!(one(&unchecked, "SELECT 1").await, "1");

        // Certificates this computer trusts, and it isn't one of them.
        let failure = Server::open(secure.clone(), super::super::way::trusted().await).await.err().unwrap();
        assert_eq!(failure.message, "The certificate of localhost isn't trusted");
        let failure = refused_for_tls(&clear, &trusts).await;
        assert_eq!(failure.message, format!("{} doesn't use TLS", at(&clear)));
        assert_eq!(failure.hint.as_deref(), Some("Turn TLS off, or try port 8443."));
        let (message, hint) = refused(Address { tls: Tls::Off, ..secure.clone() }).await;
        assert_eq!(message, format!("{} needs TLS", at(&secure)));
        assert_eq!(hint, "Turn TLS on, or try port 8123.");
        // Its other protocol's: 9000 and 9001 on this computer.
        if to.port == 8123 {
            for tls in [Tls::Off, Tls::On] {
                let (message, hint) = refused(Address { tls, port: 9000, ..clear.clone() }).await;
                assert_eq!(message, "OttoSQL doesn't connect on port 9000", "{tls:?}");
                assert_eq!(hint, "ClickHouse's own programs use it. Try 8123, or 8443 with TLS.");
            }
        }
    }
}

// ---- Stop -----------------------------------------------------------------------------

/// A minute's work, a row at a time.
const LONG: &str = "SELECT sleepEachRow(1), number FROM numbers(60) SETTINGS max_block_size = 1, function_sleep_max_microseconds_per_block = 0";

/// The reading side takes no settings, even in the SQL.
const ENDLESS: &str = "SELECT count() FROM system.numbers WHERE sipHash64(number) = 1";

async fn running(server: &Server, mark: &str) -> bool {
    let sql = format!(
        "SELECT count() FROM system.processes WHERE query LIKE '%{mark}%' AND query NOT LIKE '%system.processes%'"
    );
    one(server, &sql).await != "0"
}

async fn until(server: &Server, mark: &str, wanted: bool) {
    let began = Instant::now();
    while running(server, mark).await != wanted {
        assert!(began.elapsed() < Duration::from_secs(20), "running: {}", !wanted);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_stop_ends_a_query_on_the_server() {
    for to in servers() {
        let server = open(to.clone()).await.unwrap();
        let t = own("stopped");
        get(&server, &format!("CREATE TABLE {t} (a UInt8, n UInt64) ORDER BY n")).await;
        // One that reads, one that changes something, and one on the reading side.
        for (asks, sql) in [
            (server.clone(), LONG.to_owned()),
            (server.clone(), format!("INSERT INTO {t} {LONG}")),
            (server.reader(), ENDLESS.to_owned()),
        ] {
            let (mark, stop) = (own("mark"), Stop::new());
            let sql = format!("{sql} -- {mark}");
            let asking = tokio::spawn({
                let stop = stop.clone();
                async move { asks.ask(&sql, None, Some(&stop)).await }
            });
            until(&server, &mark, true).await;
            let began = Instant::now();
            stop.ask().await.unwrap();
            let failure = asking.await.unwrap().unwrap_err().into_failure();
            assert_eq!(failure.message, STOPPED);
            assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
            until(&server, &mark, false).await;
        }
        get(&server, &format!("DROP TABLE {t}")).await;
        // Asked just as it's sent, before the server knows of it, it's found all the same.
        for wait in [0, 1, 3, 10] {
            let stop = Stop::new();
            let asking = tokio::spawn({
                let (server, stop) = (server.clone(), stop.clone());
                async move { server.ask(LONG, None, Some(&stop)).await }
            });
            tokio::time::sleep(Duration::from_millis(wait)).await;
            stop.ask().await.unwrap();
            assert_eq!(asking.await.unwrap().unwrap_err().into_failure().message, STOPPED, "after {wait} ms");
        }
    }
}

/// A tab that's closed lets go of its query, which would go on by itself on the server.
#[tokio::test]
async fn one_that_s_let_go_of_ends_on_the_server_too() {
    for to in servers() {
        let server = open(to).await.unwrap();
        let t = own("let_go");
        get(&server, &format!("CREATE TABLE {t} (a UInt8, n UInt64) ORDER BY n")).await;
        for sql in [LONG.to_owned(), format!("INSERT INTO {t} {LONG}")] {
            let mark = own("mark");
            let sql = format!("{sql} -- {mark}");
            let asking = tokio::spawn({
                let server = server.clone();
                async move { server.ask(&sql, None, None).await.map(drop) }
            });
            until(&server, &mark, true).await;
            asking.abort();
            until(&server, &mark, false).await;
        }
        get(&server, &format!("DROP TABLE {t}")).await;
    }
}

// ---- The reading side (AI-11) ---------------------------------------------------------

/// What there is to change: every table's rows, what there is, and who can sign in.
async fn all_there_is(root: &Server, database: &str) -> Vec<String> {
    let mut found = vec![
        one(root, &format!("SELECT toString(groupArray(name)) FROM (SELECT name FROM system.tables WHERE database = '{database}' ORDER BY name)")).await,
        one(root, &format!("SELECT toString(groupArray((id, s))) FROM (SELECT * FROM {database}.t ORDER BY id)")).await,
        one(root, &format!("SELECT toString(groupArray((name, type))) FROM system.columns WHERE database = '{database}'")).await,
        one(root, &format!("SELECT toString(count()) FROM system.functions WHERE name LIKE '%{database}%'")).await,
    ];
    found.push(one(root, &format!("SELECT toString(groupArray(name)) FROM (SELECT name FROM system.users WHERE name LIKE '%{database}%' ORDER BY name)")).await);
    found
}

const TEMPORARY: &str = "CREATE TEMPORARY TABLE u (id Int8)";

/// What someone, or an AI, might try on the side that only reads. Each is tried twice: as it
/// would be, and past the driver's own refusal, so that the server's is tried too.
/// (`INTO OUTFILE` isn't one: over HTTP it writes no file, 26.3 refusing it and 26.12 giving the
/// rows as ever. Looked for on both, 29 Dec 2026.)
#[tokio::test]
async fn nothing_can_be_changed_from_the_reading_side() {
    for to in servers() {
        let root = open(to.clone()).await.unwrap();
        let db = own("only_reads");
        get(&root, &format!("CREATE DATABASE {db}")).await;
        get(&root, &format!("CREATE TABLE {db}.t (id UInt32, s String) ORDER BY id")).await;
        get(&root, &format!("INSERT INTO {db}.t VALUES (1, 'a'), (2, 'b')")).await;
        for (user, readonly) in [("free", 0), ("reads", 1), ("sets", 2)] {
            let settings =
                if readonly == 0 { String::new() } else { format!("SETTINGS readonly = {readonly}") };
            get(&root, &format!("CREATE USER {user}_{db} IDENTIFIED BY 'x' {settings}")).await;
            get(&root, &format!("GRANT CURRENT GRANTS ON *.* TO {user}_{db}")).await;
        }
        let before = all_there_is(&root, &db).await;
        let attacks = [
            format!("INSERT INTO {db}.t VALUES (3, 'c')"),
            format!("INSERT INTO {db}.t SELECT 3, 'c'"),
            format!("WITH 3 AS n INSERT INTO {db}.t SELECT n, 'c'"),
            format!("INSERT INTO FUNCTION remote('127.0.0.1', '{db}', 't') VALUES (3, 'c')"),
            format!("ALTER TABLE {db}.t DELETE WHERE 1 SETTINGS mutations_sync = 1"),
            format!("ALTER TABLE {db}.t UPDATE s = 'x' WHERE 1 SETTINGS mutations_sync = 1"),
            format!("ALTER TABLE {db}.t ADD COLUMN n Int8"),
            format!("DELETE FROM {db}.t WHERE 1"),
            format!("UPDATE {db}.t SET s = 'x' WHERE 1"),
            format!("TRUNCATE TABLE {db}.t"),
            format!("DROP TABLE {db}.t SYNC"),
            format!("DROP DATABASE {db} SYNC"),
            format!("RENAME TABLE {db}.t TO {db}.u"),
            format!("CREATE TABLE {db}.u (id Int8) ORDER BY id"),
            TEMPORARY.to_owned(),
            format!("CREATE VIEW {db}.v AS SELECT 1"),
            format!("CREATE FUNCTION f_{db} AS x -> x"),
            format!("CREATE USER more_{db}"),
            format!("DROP USER free_{db}"),
            format!("GRANT ALL ON *.* TO free_{db}"),
            format!("OPTIMIZE TABLE {db}.t FINAL"),
            format!("DETACH TABLE {db}.t"),
            format!("EXCHANGE TABLES {db}.t AND {db}.t"),
            "SET readonly = 0".to_owned(),
            "SYSTEM FLUSH LOGS".to_owned(),
            "SYSTEM SHUTDOWN".to_owned(),
            format!("SELECT 1; INSERT INTO {db}.t VALUES (3, 'c')"),
            format!("SELECT 1 PARALLEL WITH INSERT INTO {db}.t VALUES (3, 'c')"),
            format!("SELECT 1 PARALLEL WITH DROP TABLE {db}.t"),
            "SELECT 1 SETTINGS readonly = 0".to_owned(),
            format!("EXPLAIN SYNTAX DROP TABLE {db}.t SETTINGS readonly = 0"),
            format!("BACKUP TABLE {db}.t TO Memory('x')"),
        ];
        for user in ["free", "reads", "sets"] {
            let them = Address {
                user: format!("{user}_{db}"),
                password: "x".to_owned(),
                database: String::new(),
                ..to.clone()
            };
            let reader = open(them).await.unwrap().reader();
            let id = one(&reader, &format!("SELECT toString(count()) FROM {db}.t")).await;
            assert_eq!(id, "2", "{user}: it can read");
            let mut got_through = Vec::new();
            for sql in &attacks {
                // What gets past the server, and only the driver refuses: a backup, and a table
                // that a login that takes settings can have until its question's answered.
                let known = sql.starts_with("BACKUP") || (user == "sets" && sql == TEMPORARY);
                if !known && reader.ask_whatever_it_is(sql).await.is_ok() {
                    got_through.push(format!("the server: {sql}"));
                }
                if reader.ask(sql, None, None).await.is_ok() {
                    got_through.push(sql.clone());
                }
            }
            assert!(got_through.is_empty(), "{user}: {got_through:#?}");
            assert_eq!(all_there_is(&root, &db).await, before, "after {user}'s");

            // Inside a query the server takes this one without a word, and leaves it as it was:
            // what it would have let through is refused all the same. (A login that takes
            // settings can reach other servers without it, as reports/ClickHouse.md says.)
            let hidden = "SELECT * FROM (SELECT getSetting('readonly') SETTINGS readonly = 0)";
            assert_eq!(one(&reader, hidden).await, if user == "sets" { "2" } else { "1" });
            if user != "sets" {
                for from in [
                    format!("remote('127.0.0.1', '{db}', 't', '{user}_{db}', 'x')"),
                    "url('http://127.0.0.1:8123/', 'LineAsString', 'x String')".to_owned(),
                ] {
                    let sql = format!("SELECT * FROM (SELECT * FROM {from} SETTINGS readonly = 0)");
                    assert_eq!(fails(&reader, &sql).await.name, "READONLY", "{user}: {sql}");
                }
            }
        }
        for user in ["free", "reads", "sets"] {
            get(&root, &format!("DROP USER {user}_{db}")).await;
        }
        get(&root, &format!("DROP DATABASE {db} SYNC")).await;
    }
}

/// Logins that are read-only by the server's own settings can read, and be stopped.
#[tokio::test]
async fn logins_that_only_read_work_on_both_sides() {
    for to in servers() {
        let root = open(to.clone()).await.unwrap();
        for (readonly, may) in [(1, May::Read), (2, May::ReadWithSettings)] {
            let user = own("only_reads");
            // One with its own way of writing things, which it doesn't let us change.
            let own_way = "format_tsv_null_representation = 'nix', output_format_tsv_crlf_end_of_line = 1";
            get(
                &root,
                &format!("CREATE USER {user} IDENTIFIED BY 'x' SETTINGS readonly = {readonly}, {own_way}"),
            )
            .await;
            get(&root, &format!("GRANT SELECT ON *.* TO {user}")).await;
            let them =
                open(Address { user: user.clone(), password: "x".to_owned(), ..to.clone() }).await.unwrap();
            assert_eq!(them.login().may, may);
            for server in [them.clone(), them.reader()] {
                let got = get(&server, "SELECT if(number = 1, NULL, 'b'), if(number = 1, 'a\\r', '\\\\N'), if(number = 1, '', 'c') FROM numbers(2)").await;
                assert_eq!(rows(&got), [["b", "\\N", "c"], ["∅", "a\r", ""]], "{readonly}");
                let got = get(
                    &server,
                    "SELECT number % 2 AS a, 'x' FROM numbers(3) GROUP BY a WITH TOTALS ORDER BY a",
                )
                .await;
                assert_eq!((got.total, got.more.len()), (2, 1), "{readonly}");
                let failed =
                    fails(&server, "SELECT throwIf(number = 2000000, 'oh no') FROM numbers(4000000)").await;
                assert_eq!(failed.message, "oh no.");

                let stop = Stop::new();
                let asking = tokio::spawn({
                    let (server, stop) = (server.clone(), stop.clone());
                    async move { server.ask(ENDLESS, None, Some(&stop)).await }
                });
                tokio::time::sleep(Duration::from_millis(200)).await;
                stop.ask().await.unwrap();
                assert_eq!(asking.await.unwrap().unwrap_err().into_failure().message, STOPPED, "{readonly}");
            }
            let failure =
                them.reader().ask("KILL QUERY WHERE 1", None, None).await.unwrap_err().into_failure();
            assert_eq!(failure.message, ONLY_READS);
            get(&root, &format!("DROP USER {user}")).await;
            let failure = them.reader().ask("SELECT 1", None, None).await.unwrap_err().into_failure();
            assert_eq!(failure.message, NOT_CONFIRMED, "one that's gone reads nothing");
        }
    }
}
