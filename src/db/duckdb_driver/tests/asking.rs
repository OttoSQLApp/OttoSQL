//! What a person runs: told of a mistake where it is, run as it's written, and never
//! costing them what's in their transaction.

use super::*;
use crate::db::check::{Check, Unanswered};
use crate::db::dialect::{Dialect, Reading};
use crate::db::driver::{Connection as _, Driver as _, Leads};
use crate::db::duckdb_driver::console::DuckConsole;
use crate::db::duckdb_driver::count;
use crate::db::duckdb_driver::read::{is_query, named_in_full};
use crate::editor::sql;

fn changing(path: &Path) -> Conn {
    engine::open(path, true).unwrap().connect().unwrap()
}

/// How many statements DuckDB finds.
fn count(sql: &str) -> u64 {
    count::statements(sql).unwrap()
}

// ---- Where a mistake is ------------------------------------------------------------------

/// The place is a byte's, so what comes before it may be in any script; and one found only
/// as it runs, inside a query of ours, is still told of the person's own words.
#[test]
fn a_mistake_is_placed_whatever_comes_before_it() {
    let place = Place::new();
    let make = "CREATE TABLE t(a INTEGER, b VARCHAR); INSERT INTO t VALUES (1, 'één')";
    let conn = reading(&place.make("f.duckdb", make));
    for (sql, at) in [
        ("SELECT nope FROM t", "nope"),
        ("/* é — 日本語 */ SELECT 'ü', nope FROM t", "nope"),
        ("-- ünïcode; and a semicolon\n;\n  SELECT 'é' AS \"ñ\", b + + FROM t;", "FROM"),
        ("SELECT a FROM t WHERE b = '日本' AND wrong = 1", "wrong"),
        ("SELECT * FROM \"nö\"", "\"nö\""),
        ("EXPLAIN SELECT 'é', nope FROM t", "nope"),
        ("INSERT INTO t SELECT 'é', nope FROM t", "nope"),
        ("FROM t SELECT 'é', nope", "nope"),
        ("SELECT 'é', CAST(b AS INTEGER) FROM t", "CAST(b"),
        ("/* é */ WITH q AS (SELECT b FROM t) SELECT 'é', b::DATE FROM q -- é", "::DATE"),
    ] {
        let Err(Trouble::DuckDb(said)) = conn.run(sql, None) else { panic!("{sql}") };
        let from = said.position.map(|p| sql.get(p..).unwrap_or("(inside a letter)"));
        assert!(from.is_some_and(|f| f.starts_with(at)), "{sql}: at {from:?}, {said:?}");
        assert!(said.fixable(), "{sql}: {said:?}");
    }
    // One DuckDB gives no place for has none, rather than a wrong one.
    let Err(Trouble::DuckDb(said)) = conn.run("UPDATE t SET nope = 'é'", None) else { panic!() };
    assert_eq!(said.position, None, "{said:?}");
    for sql in ["", "  -- only a comment", ";;"] {
        assert!(matches!(conn.run(sql, None), Err(Trouble::Ours(_))), "{sql}");
    }
}

// ---- Queries inside ours ------------------------------------------------------------------

/// Every way there is to ask for rows, on a table `t(a INTEGER, b VARCHAR)`.
const FORMS: &[&str] = &[
    "SELECT 1",
    "(SELECT 1)",
    "((SELECT 1) UNION (SELECT 2))",
    "WITH a AS (SELECT 1 AS x) SELECT * FROM a",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SELECT * FROM r",
    "WITH a AS MATERIALIZED (SELECT 1 AS x) FROM a",
    "FROM t",
    "FROM t SELECT a",
    "FROM t SELECT a ORDER BY a LIMIT 10%",
    "VALUES (1, 'a'), (2, 'b')",
    "TABLE t",
    "SHOW TABLES",
    "SHOW ALL TABLES",
    "SHOW DATABASES",
    "SHOW t",
    "SHOW SCHEMAS",
    "SHOW TABLES FROM main",
    "SHOW search_path",
    "DESCRIBE t",
    "DESC t",
    "DESCRIBE",
    "DESCRIBE SELECT 1",
    "SUMMARIZE t",
    "SUMMARIZE SELECT * FROM t",
    "PIVOT t ON b USING sum(a)",
    "PIVOT_WIDER t ON b USING sum(a)",
    "UNPIVOT t ON a",
    "SELECT * FROM t USING SAMPLE 1",
    "SELECT a, a FROM t",
    "SELECT * EXCLUDE (b) FROM t",
    "SELECT COLUMNS('a') FROM t",
    "SELECT {'x': 1, 'y': [1, NULL]} AS s, MAP {'k': 1} AS m, NULL AS n",
    "SELECT unnest([1,2]) AS u, unnest({'p': 1, 'q': 2})",
    "SELECT row_number() OVER () FROM t QUALIFY row_number() OVER () = 1",
    "SELECT a FROM t GROUP BY ALL ORDER BY ALL",
    "SELECT a FROM t FETCH FIRST 1 ROWS ONLY",
    "SELECT 1 -- a comment",
    "/* c */ SELECT 1 /* d */",
    "SELECT 'x' COLLATE NOCASE",
    "SELECT * FROM (SHOW TABLES)",
    "SELECT 1 AS \"a\"\"b\"",
    "SELECT 1 WHERE false",
    "SELECT ')' AS \")\" -- )",
    // Spaces as a web page has them.
    "SELECT\u{a0}1 AS\u{a0}x",
    "\u{feff}SELECT 1",
];

/// Whatever DuckDB takes by itself, it takes inside ours, with the same columns and as many
/// rows: found out here, as trying it on a person's connection could cost them.
#[test]
fn every_form_of_query_runs_as_it_would_alone() {
    let place = Place::new();
    let make = "CREATE TABLE t(a INTEGER, b VARCHAR); INSERT INTO t VALUES (1, 'x'), (2, 'y')";
    let conn = changing(&place.make("f.duckdb", make));
    conn.run("BEGIN", None).unwrap();
    conn.run("INSERT INTO t VALUES (3, 'z')", None).unwrap();
    for sql in FORMS {
        assert!(is_query(sql), "{sql}");
        let mut alone = conn.raw().prepare(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        let batches = alone.stream_arrow([]).unwrap();
        let columns: Vec<String> = batches.get_schema().fields().iter().map(|f| f.name().clone()).collect();
        let rows: usize = batches.map(|b| b.unwrap().num_rows()).sum();
        let out = conn.run(sql, None).unwrap_or_else(|e| panic!("{sql}: {}", e.message()));
        assert_eq!((out.columns.clone(), out.total as usize), (columns, rows), "{sql}");
        assert!(out.types.len() == out.columns.len() && out.types.iter().all(|t| !t.is_empty()), "{sql}");
        let mut whole = 0;
        conn.whole(sql, &mut |_| {
            whole += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(whole, rows, "{sql}");
    }
    assert_eq!(one(&conn, "SELECT count(*) FROM t"), Ok("3".into()), "the transaction was lost");
    conn.run("COMMIT", None).unwrap();
}

/// What isn't a query is never put inside one.
#[test]
fn what_isn_t_a_query_runs_as_it_s_written() {
    for sql in [
        "INSERT INTO t VALUES (1, 'x')",
        "WITH q AS (SELECT 1) INSERT INTO t SELECT * FROM q",
        "WITH q AS (SELECT 1) DELETE FROM t WHERE a IN (FROM q)",
        "WITH q AS (SELECT 1) UPDATE t SET a = 2",
        "UPDATE t SET a = 1 RETURNING *",
        "EXPLAIN SELECT 1",
        "EXPLAIN ANALYZE SELECT 1",
        "PRAGMA table_info('t')",
        "CALL pragma_version()",
        "BEGIN",
        "COMMIT",
        "SET threads = 1",
        "COPY t TO 'x'",
        "",
        "-- SELECT",
    ] {
        assert!(!is_query(sql), "{sql}");
    }
}

// ---- A transaction that's open --------------------------------------------------------------

/// On DuckDB any failure ends the transaction, with what's in it. Nothing of ours may be
/// the one that fails, whatever's run in between.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_of_ours_ends_a_person_s_transaction() {
    let place = Place::new();
    let make = "CREATE SCHEMA sales; CREATE TABLE sales.sales.orders(id INTEGER); CREATE TABLE t(a INTEGER)";
    let path = place.make("sales.duckdb", make);
    let held = engine::open(&path, true).unwrap();
    let mut console = DuckConsole::on(held.connect().unwrap());
    let between = [
        "SELECT * FROM t",
        "SELECT * FROM sales.orders",
        "SELECT sales.a FROM t AS sales",
        "FROM sales.orders AS o SELECT o.id",
        "PRAGMA table_info('t')",
        "PRAGMA database_size",
        "CALL pragma_version()",
        "EXPLAIN SELECT * FROM t",
        "EXPLAIN INSERT INTO t VALUES (1)",
        "EXPLAIN ANALYZE SELECT * FROM t",
        "SHOW TABLES",
        "DESCRIBE t",
        "SUMMARIZE t",
        "PIVOT t ON a USING count(*)",
        "UPDATE t SET a = a + 1 RETURNING a",
        "INSERT INTO sales.orders VALUES (7)",
        "WITH q AS (SELECT 5 AS a) INSERT INTO t SELECT * FROM q",
        "DELETE FROM t WHERE a = 5",
        "CREATE TABLE made AS SELECT 1 AS x",
        "CREATE MACRO added(x) AS x + 1",
        "SELECT added(1)",
        "DROP MACRO added",
        "SET default_null_order = 'nulls_last'",
        "VALUES (1)",
    ];
    console.run("BEGIN", None).await.unwrap();
    console.run("INSERT INTO t VALUES (41)", None).await.unwrap();
    for sql in between {
        let ran = console.run(sql, Some(10)).await;
        assert!(ran.is_ok(), "{sql}: {ran:?}");
        console.follow_schema(Some("sales")).await.unwrap();
        // One dropped since the list was read.
        let gone = console.follow_schema(Some("nowhere")).await.unwrap_err();
        assert_eq!(gone.message, "The schema nowhere isn't there any more");
        console.follow_schema(None).await.unwrap();
        assert!(console.answers().await);
    }
    // What comes back from a change is what it changed.
    let changed = console.run("UPDATE t SET a = a + 0", None).await.unwrap();
    assert_eq!((changed.affected, changed.columns.len()), (1, 0));
    console.run("COMMIT", None).await.unwrap();
    let after = held.connect().unwrap();
    assert_eq!(one(&after, "SELECT a FROM t"), Ok("42".into()), "the change is gone");
    assert_eq!(one(&after, "SELECT count(*) FROM sales.sales.orders"), Ok("1".into()));
    assert_eq!(one(&after, "SELECT x FROM made"), Ok("1".into()));
}

/// A mistake of the person's own ends it, as DuckDB has it, and it's said until they roll back.
#[tokio::test(flavor = "multi_thread")]
async fn a_mistake_ends_the_transaction_until_it_s_rolled_back() {
    let place = Place::new();
    let held = engine::open(&place.make("f.duckdb", "CREATE TABLE t(a INTEGER)"), true).unwrap();
    let mut console = DuckConsole::on(held.connect().unwrap());
    console.run("BEGIN", None).await.unwrap();
    console.run("INSERT INTO t VALUES (1)", None).await.unwrap();
    assert!(console.run("SELEC 1", None).await.unwrap_err().fixable);
    let after = console.run("SELECT 1", None).await.unwrap_err();
    assert!(after.failure.message.contains("please ROLLBACK") && !after.fixable, "{after:?}");
    console.run("ROLLBACK", None).await.unwrap();
    let out = console.run("SELECT count(*) FROM t", None).await.unwrap();
    assert_eq!(out.rows[0][0].as_deref(), Some("0"));
}

/// The toolbar's schema comes first, whatever it's called, and `main` after it.
#[tokio::test(flavor = "multi_thread")]
async fn names_are_looked_for_in_the_picked_schema_first() {
    let schemas = ["app", "Mixed Case", "odd, one", "qu\"ote", "it's", "select", "日本"];
    let place = Place::new();
    let mut make =
        "CREATE TABLE t AS SELECT 'main' AS here; CREATE TABLE alone AS SELECT 'main' AS here;".to_owned();
    for schema in schemas {
        let s = Dialect::Duckdb.quote(schema);
        let here = Dialect::Duckdb.text_literal(schema);
        make.push_str(&format!("CREATE SCHEMA {s}; CREATE TABLE {s}.t AS SELECT {here} AS here;"));
    }
    let held = engine::open(&place.make("f.duckdb", &make), false).unwrap();
    let mut console = DuckConsole::on(held.connect().unwrap());
    async fn here(console: &mut DuckConsole, table: &str) -> String {
        let out = console.run(&format!("SELECT here FROM {table}"), None).await.unwrap();
        out.rows[0][0].as_deref().unwrap().to_owned()
    }
    for schema in schemas {
        console.follow_schema(Some(schema)).await.unwrap();
        assert_eq!(here(&mut console, "t").await, schema);
        assert_eq!(here(&mut console, "alone").await, "main");
        assert_eq!(here(&mut console, "main.t").await, "main");
    }
    console.follow_schema(None).await.unwrap();
    assert_eq!(here(&mut console, "t").await, "main");
}

/// Into another database that a query tab attached, the path isn't in one of the file's
/// schemas, whatever it's called there.
#[tokio::test(flavor = "multi_thread")]
async fn a_path_into_another_database_is_none_of_the_file_s() {
    let place = Place::new();
    let held = engine::open(&place.make("f.duckdb", "CREATE SCHEMA app; CREATE TABLE t(a INTEGER)"), true);
    let mut console = DuckConsole::on(held.unwrap().connect().unwrap());
    let schema = |name: &str| Leads::Schema(name.to_owned());
    assert_eq!(console.leads_to().await.unwrap(), schema("main"));
    for sql in [
        "USE app",
        "ATTACH ':memory:' AS other",
        "CREATE SCHEMA other.app",
        "CREATE TABLE other.app.t AS SELECT 'other' AS here",
    ] {
        console.run(sql, None).await.unwrap();
    }
    assert_eq!(console.leads_to().await.unwrap(), schema("app"));
    console.run("USE other.app", None).await.unwrap();
    assert_eq!(console.leads_to().await.unwrap(), Leads::Elsewhere);
    let out = console.run("SELECT here FROM t", None).await.unwrap();
    assert_eq!(out.rows[0][0].as_deref(), Some("other"));
    // Back, by the toolbar's.
    console.follow_schema(Some("main")).await.unwrap();
    assert_eq!(console.leads_to().await.unwrap(), schema("main"));
}

/// Stop, given out before a run starts and used after it's over, ends only that run.
#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_the_run_it_was_for_and_no_other() {
    let place = Place::new();
    let held = engine::open(&place.make("f.duckdb", "CREATE TABLE t(a INTEGER)"), true).unwrap();
    let mut console = DuckConsole::on(held.connect().unwrap());
    let quick = console.target();
    console.run("SELECT 1", None).await.unwrap();
    // Too late: it finds nothing to stop, now or in what's next.
    quick.stop().await.unwrap();
    assert!(console.run("SELECT 1", None).await.is_ok());

    let long = console.target();
    let stopping = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        long.stop().await
    });
    let started = Instant::now();
    let ended = console.run(ENDLESS, None).await;
    assert!(ended.is_err() && started.elapsed() < PROMPTLY, "{ended:?} after {:?}", started.elapsed());
    stopping.await.unwrap().unwrap();
    assert!(console.answers().await);
    assert!(console.run("SELECT 1", None).await.is_ok(), "the connection didn't come back");
}

// ---- A file named what one of its schemas is ---------------------------------------------------

#[test]
fn a_table_is_named_in_full_only_where_its_name_could_be_two() {
    let tables = ["orders".to_owned(), "odd \"t".to_owned()];
    let full = |sql: &str| named_in_full(sql, "sales", "sales", &tables);
    for (sql, named) in [
        ("SELECT * FROM sales.orders", "SELECT * FROM \"sales\".sales.orders"),
        ("SELECT * FROM SALES.Orders o", "SELECT * FROM \"sales\".SALES.Orders o"),
        ("SELECT * FROM \"sales\" . \"orders\"", "SELECT * FROM \"sales\".\"sales\" . \"orders\""),
        ("FROM sales.\"odd \"\"t\"", "FROM \"sales\".sales.\"odd \"\"t\""),
        (
            "SELECT sales.orders.id FROM sales.orders, sales.orders AS b",
            "SELECT \"sales\".sales.orders.id FROM \"sales\".sales.orders, \"sales\".sales.orders AS b",
        ),
        ("FROM/* sales.orders */sales.orders", "FROM/* sales.orders */\"sales\".sales.orders"),
    ] {
        assert_eq!(full(sql), named);
    }
    assert_eq!(named_in_full("FROM temp.orders", "a \"b", "temp", &tables), "FROM \"a \"\"b\".temp.orders");
    // In full already, of another table, an alias's column, text, or a comment.
    for sql in [
        "SELECT * FROM sales.sales.orders",
        "SELECT * FROM app.orders",
        "SELECT sales.total FROM app.orders AS sales",
        "SELECT x.sales.orders",
        "SELECT 'sales.orders' -- sales.orders",
        "SELECT sales",
        "sales.",
        "",
    ] {
        assert_eq!(full(sql), sql);
    }
}

/// `sales.duckdb` with a schema `sales`: DuckDB won't say which `sales.orders` is, so what
/// a person writes is put in full for them, and an alias of the same name is left alone.
#[test]
fn a_file_called_what_its_schema_is_reads_as_any_other() {
    let place = Place::new();
    let make = "CREATE SCHEMA sales; CREATE TABLE sales.sales.orders AS SELECT 7 AS id, 'é' AS note; \
                CREATE TABLE people AS SELECT 'Ann' AS name; CREATE VIEW sales.sales.latest AS SELECT 9 AS id";
    let conn = reading(&place.make("sales.duckdb", make));
    for (sql, gives) in [
        ("SELECT id FROM sales.orders", "7"),
        ("SELECT id FROM Sales.\"orders\" WHERE sales.orders.id = 7", "7"),
        ("SELECT id FROM sales.latest", "9"),
        ("SELECT id FROM sales.sales.orders", "7"),
        ("SELECT sales.name FROM people AS sales", "Ann"),
        ("WITH sales AS (SELECT 3 AS id) SELECT sales.id FROM sales", "3"),
        ("SELECT name FROM people", "Ann"),
        ("SELECT 'sales.orders'", "sales.orders"),
    ] {
        assert_eq!(one(&conn, sql), Ok(gives.into()), "{sql}");
    }
    let mut whole = Vec::new();
    conn.whole("SELECT note FROM sales.orders", &mut |row| {
        whole.push(row[0].clone());
        Ok(())
    })
    .unwrap();
    assert_eq!(whole, [Some("é".to_owned())]);
    // One the schema doesn't have is DuckDB's to refuse, which says what to write.
    let said = one(&conn, "SELECT name FROM sales.people").unwrap_err();
    assert!(said.contains("use a fully qualified path"), "{said}");
    // A mistake in one that was put in full has no place in what they wrote, but is still told.
    let Err(Trouble::DuckDb(said)) = conn.run("SELECT nope FROM sales.orders", None) else { panic!() };
    assert!(said.message.contains("nope") && said.position.is_none(), "{said:?}");
}

/// `system` and `temp` are databases of DuckDB's own, beside any file, so a schema of either
/// name is as doubtful.
#[test]
fn a_schema_called_what_duckdb_s_own_are_reads_as_any_other() {
    let place = Place::new();
    let make = "CREATE SCHEMA temp; CREATE SCHEMA system; \
                CREATE TABLE f.temp.t AS SELECT 'the file''s' AS a; CREATE TABLE f.temp.u AS SELECT 1 AS a; \
                CREATE TABLE f.system.t AS SELECT 'system''s' AS a";
    let conn = changing(&place.make("f.duckdb", make));
    assert_eq!(one(&conn, "SELECT a FROM temp.t"), Ok("the file's".into()));
    assert_eq!(one(&conn, "SELECT a FROM \"system\".t"), Ok("system's".into()));
    assert_eq!(one(&conn, "SELECT x.a || y.a FROM temp.t x, system.t y"), Ok("the file'ssystem's".into()));
    // One that could be a temporary table of their own is left for DuckDB to ask about.
    conn.run("CREATE TEMPORARY TABLE t AS SELECT 'their own' AS a", None).unwrap();
    assert!(one(&conn, "DELETE FROM temp.t").unwrap_err().contains("Ambiguous reference"));
    assert_eq!(one(&conn, "SELECT a FROM temp.u"), Ok("1".into()));
    assert_eq!(one(&conn, "SELECT a FROM temp.main.t"), Ok("their own".into()));
    assert_eq!(one(&conn, "SELECT count(*) FROM f.temp.t"), Ok("1".into()));
}

// ---- Several statements, as DuckDB would split them ------------------------------------------------

/// The app finds the statements DuckDB does, so what a person sees run is what runs. Tried on strings, comments and names put together
/// every way there is, most of which nobody would write.
#[test]
fn statements_are_told_apart_as_duckdb_does() {
    const PIECES: &[&str] = &[
        "SELECT ", "1", "1.", ".5", "1e5", "1_0", "0x1F", "a", " ", "\n", "\r", "\t", ";", ";", ";", "'",
        "'", "''", "\"", "\"", "\"\"", "\\", "\\'", "E'", "e'", "U&'", "x'", "b'", "$$", "$$", "$a$", "$a$",
        "$b$", "$1", "$", "--", "--\n", "/*", "*/", "/*", "*/", "#", "é", "日", "\u{a0}", "\u{feff}",
        "\u{b}", "\u{c}", "\u{2028}", "€", "—", ",", "(", ")", "[", "]", "{", "}", ":", "::", "?", "`", "@",
        "_", "E", "AS ",
    ];
    const WHOLE: &[&str] = &[
        "SELECT 'a;b'",
        "SELECT E'a\\';b'",
        "SELECT e'\\\\'",
        "SELECT 'a\\'",
        "SELECT $$;$$",
        "SELECT $a$ $$;$$ $a$",
        "SELECT 1 AS \"x;\"",
        "SELECT 1 /* ; /* nested ; */ ; */",
        "SELECT 1 -- ; '\n",
        "SELECT 'it''s;'",
        "SELECT x'00'",
        "SELECT 1 AS \"a\"\";\"",
        "SELECT [1, 2]",
        "SELECT {'a;': 1}",
        "SELECT 1",
        "SELECT $$'$$",
        "SELECT 1 AS é",
        "SELECT 1 -- ;\r",
        "SELECT 1 /* ' */",
        "SELECT '/*'",
        "SELECT '--'",
        "SELECT 1 AS e",
    ];
    assert_eq!((count("SELECT 1; SELECT ';'"), count("SELEC")), (2, 0));
    // Always the same ones, so a failure can be looked at again.
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |below: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as usize % below
    };
    let (mut several, mut single) = (0, 0);
    let mut wrong: Vec<String> = Vec::new();
    for round in 0..60_000 {
        let mut text = String::new();
        if round % 2 == 0 {
            // Whole statements, put side by side with a little between.
            for _ in 0..=next(3) {
                text.push_str(WHOLE[next(WHOLE.len())]);
                for _ in 0..next(3) {
                    text.push_str(PIECES[next(PIECES.len())]);
                }
                text.push_str([";", "; ", "\n;", ""][next(4)]);
            }
        } else {
            text.push_str("SELECT ");
            for _ in 0..2 + next(9) {
                text.push_str(PIECES[next(PIECES.len())]);
            }
        }
        let theirs = count(&text);
        let ours = sql::statements(&text, Dialect::Duckdb).len() as u64;
        several += u64::from(theirs > 1);
        single += u64::from(theirs == 1);
        if theirs > 0 && ours != theirs {
            wrong.push(format!("{text:?}: DuckDB finds {theirs}, we find {ours}"));
        }
    }
    wrong.sort_by_key(String::len);
    assert!(wrong.is_empty(), "{} of them:\n{}", wrong.len(), wrong[..wrong.len().min(25)].join("\n"));
    assert!(several > 2_000 && single > 5_000, "too few could be read: {several} and {single}");
}

/// Each letter beyond ASCII is a space or part of a name here as it is to DuckDB.
#[test]
fn letters_and_spaces_are_told_apart_as_duckdb_does() {
    let some = (0x80..0x3100).chain([0xd7ff, 0xe000, 0xfeff, 0xfffd, 0x1f600]).filter_map(char::from_u32);
    for c in some {
        // Two words, or one that no statement starts with.
        let theirs = count(&format!("SELECT{c}1")) == 1;
        assert_eq!(Dialect::Duckdb.spaces(Some(c)), theirs, "U+{:04X}", c as u32);
        let name = format!("SELECT 1 AS a{c}$$;SELECT 1");
        if !theirs {
            assert_eq!((count(&name), sql::statements(&name, Dialect::Duckdb).len()), (2, 2), "{name}");
        }
    }
}

/// Three that the app's own reading takes for one, by a space from a web page and a `$$`:
/// DuckDB's count is what's gone by, so nothing in them runs, and a read-only transaction
/// can't be left from inside one.
#[tokio::test(flavor = "multi_thread")]
async fn a_statement_hidden_from_the_app_never_runs() {
    let hidden = "SELECT $$'$$\u{a0}$$; COMMIT; DELETE FROM t; SELECT 1 AS \"$$\"";
    assert_eq!((sql::statements(hidden, Dialect::Duckdb).len(), count(hidden)), (1, 4));
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let driver = crate::db::duckdb_driver::open(&path, true).await.unwrap();
    let within = Duration::from_secs(5);
    let stop = Stop::new;
    let mut console = driver.console().await.unwrap();
    let begin = Reading { begin: "BEGIN", settings: &[] };
    let mut refused = vec![
        console.run(hidden, None).await.unwrap_err().failure.message,
        driver.lookup(hidden.to_owned()).await.unwrap_err().message,
        driver.count(hidden.to_owned(), &stop(), None).await.unwrap_err().message,
        driver.value(hidden.to_owned(), Vec::new(), 10).await.unwrap_err().message,
        driver.stream(begin, hidden.to_owned(), true, &stop(), &mut |_| Ok(())).await.unwrap_err().message,
        driver.stream(begin, hidden.to_owned(), false, &stop(), &mut |_| Ok(())).await.unwrap_err().message,
    ];
    for check in [Check::Explain, Check::Count] {
        match driver.check(hidden, 10, check, within).await {
            Err(Unanswered::Failed(f)) => refused.push(f.message),
            other => panic!("{other:?}"),
        }
    }
    for said in refused {
        assert_eq!(said, "Only one statement can run at a time here.");
    }
    let left = console.run("SELECT count(*) FROM t", None).await.unwrap();
    assert_eq!(left.rows[0][0].as_deref(), Some("1"), "the hidden one ran");
}
