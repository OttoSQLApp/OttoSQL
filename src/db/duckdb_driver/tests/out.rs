//! What goes out of a file: its rows in an export, a plan, and what's told and looked up
//! for the AI.

use super::*;
use crate::db::browse::{self, Shape, TableRef};
use crate::db::can::Can;
use crate::db::clause::RowsView;
use crate::db::dialect::Dialect;
use crate::db::export::{self, Rows};
use crate::db::{Session, check, duckdb_driver, values};
use crate::export::{Column, Format, JsonShape, Kind, NullAs, Options, Writer};
use crate::workspace::filters::{FilterColumn, value_conditions};

const D: Dialect = Dialect::Duckdb;

/// Every type at its ends, and values that could be read as something else. The last of the
/// times with a zone go, as DuckDB can't read back what it prints of them.
const VALUES: &str = r#"
    CREATE TABLE everything AS SELECT * FROM test_all_types();
    UPDATE everything SET timestamp_tz = NULL, timestamptz_array = NULL WHERE rowid = 1;
    CREATE TABLE awkward(
        id INTEGER PRIMARY KEY, words VARCHAR[], s STRUCT(a VARCHAR, "b, c" VARCHAR), m MAP(VARCHAR, VARCHAR),
        b BLOB, d DOUBLE, f FLOAT, small DECIMAL(38,38), wide DECIMAL(38,0), n BIGNUM, j JSON,
        bits BIT, blobs BLOB[], v VARCHAR, l DOUBLE[], "odd ""name""" DECIMAL(4,4)
    );
    INSERT INTO awkward VALUES
        (1, ['NULL', NULL, '', ' ', 'a, b', 'it''s', '"', '\', '[x]', '{y}', chr(10), 'null'],
            {'a': 'NULL', 'b, c': NULL}, MAP {'a=b': 'c, d', '': 'NULL'},
            '0x00FF'::BLOB, 0.1, 0.1, '0.00000000000000000000000000000000000001', 99999999999999999999999999999999999999,
            123456789012345678901234567890123456789012345678901234567890, '{"a": [1, null, "x"]}',
            '0101', ['\x00\x27'::BLOB, 'a,b'::BLOB], 'it''s \ "q"', [0.1, 'nan', 1e300], 0.5),
        (2, [], {'a': 'x''y', 'b, c': '{''a'': 1}'}, MAP {},
            '\x5Cx00''"'::BLOB, 'nan', 'inf', '0.12345678901234567890123456789012345678', -1,
            -5, 'null', '1', [], '', [], -0.5),
        (3, NULL, NULL, NULL, ''::BLOB, 1.7976931348623157e308, 3.4028235e38, NULL, NULL, NULL, '"text"',
            NULL, NULL, chr(0) || 'a' || chr(0), NULL, NULL),
        (4, ['\x41', 'tab	here', 'é日本😀'], {'a': ' lead', 'b, c': 'trail '}, MAP {'k': NULL},
            '0xzz'::BLOB, 5e-324, 1e-45, 0, 0, 0, '[1.10, 1e400]', '0', [NULL], 'NULL', [NULL], 0);
"#;

struct File {
    place: Place,
    path: PathBuf,
    session: Session,
}

impl File {
    async fn of(name: &str, sql: &str) -> Self {
        let place = Place::new();
        let path = place.make(name, sql);
        let session = Session::over(duckdb_driver::open(&path, false).await.unwrap());
        Self { place, path, session }
    }

    async fn table(&self, schema: &str, name: &str) -> (TableRef, Shape) {
        let table = TableRef { schema: Some(schema.into()), name: name.into(), is_view: false };
        let shape = browse::shape(&self.session, &table, None).await.unwrap();
        (table, shape)
    }

    /// Everything in a table as the export writes it.
    async fn exported(&self, name: &str, options: Options) -> String {
        let (table, shape) = self.table("main", name).await;
        let of = |c: &browse::Column| Column::new(&c.name, Kind::of(&c.type_name, c.is_binary()));
        let mut writer = Writer::new(Vec::new(), options, D, shape.columns.iter().map(of).collect()).unwrap();
        let rows = Rows::Table { table, shape, view: RowsView::default(), offset: 0, limit: None };
        export::read(&self.session.read_only(), &rows, &Stop::new(), |row| {
            writer.row(&row).unwrap();
            Ok(())
        })
        .await
        .unwrap();
        String::from_utf8(writer.finish().unwrap()).unwrap()
    }

    async fn printed(&self, sql: &str) -> Vec<Vec<Option<String>>> {
        let mut rows = Vec::new();
        let sql = Rows::Query { sql: sql.into() };
        export::read(&self.session.read_only(), &sql, &Stop::new(), |row| {
            rows.push(row.into_iter().map(|v| v.map(|v| v.text)).collect());
            Ok(())
        })
        .await
        .unwrap();
        rows
    }
}

// ---- Exports ------------------------------------------------------------------------------

/// Exported as SQL with its CREATE TABLE and run on an empty file, a table is the same
/// table: each value equal to what it was, not only printed alike. (A UNION's value comes
/// back as the first of its types that takes it, as DuckDB prints it without saying which.)
#[tokio::test(flavor = "multi_thread")]
async fn a_table_exported_as_sql_loads_back_the_same() {
    let file = File::of("f.duckdb", VALUES).await;
    for name in ["everything", "awkward"] {
        let (table, shape) = file.table("main", name).await;
        let ddl = file.session.catalog().structure(&table).await.unwrap().ddl;
        let options =
            Options { format: Format::Sql, into: D.quote(name), create: Some(ddl), ..Default::default() };
        let text = file.exported(name, options).await;
        let again = file.place.make(&format!("{name}.duckdb"), &text);
        // Beside a copy: the file itself is open.
        let copy = file.place.at(&format!("{name}-was.duckdb"));
        std::fs::copy(&file.path, &copy).unwrap();
        let both = Connection::open_in_memory().unwrap();
        both.execute_batch(&format!(
            "ATTACH '{}' AS was (READ_ONLY); ATTACH '{}' AS now (READ_ONLY)",
            copy.display(),
            again.display()
        ))
        .unwrap();
        let rows: i64 =
            both.query_row(&format!("SELECT count(*) FROM now.main.{name}"), [], |r| r.get(0)).unwrap();
        assert_eq!(rows, if name == "awkward" { 4 } else { 3 });
        for column in &shape.columns {
            let c = D.quote(&column.name);
            let text = if column.type_name.starts_with("UNION") { "::VARCHAR" } else { "" };
            let of = |file: &str| {
                format!("(SELECT row_number() OVER () AS n, {c}{text} AS v FROM {file}.main.{name})")
            };
            let sql = format!(
                "SELECT count(*) FROM {} was JOIN {} now USING (n) \
                 WHERE was.v IS DISTINCT FROM now.v OR typeof(was.v) <> typeof(now.v)",
                of("was"),
                of("now")
            );
            let differ: i64 = both.query_row(&sql, [], |r| r.get(0)).unwrap();
            assert_eq!(differ, 0, "{name}.{c} {}", column.type_name);
        }
    }
}

/// A CSV is read back by DuckDB itself, NULL told from empty, whatever's in the values.
#[tokio::test(flavor = "multi_thread")]
async fn a_table_exported_as_csv_is_read_back_by_duckdb() {
    let file = File::of("f.duckdb", VALUES).await;
    let options = Options { null_as: NullAs::BackslashN, ..Default::default() };
    for name in ["everything", "awkward"] {
        let text = file.exported(name, options.clone()).await;
        // A NUL ends no field, but DuckDB's reader won't have one.
        let csv = file.place.at("out.csv");
        std::fs::write(&csv, text.replace('\0', "~")).unwrap();
        let read = Connection::open_in_memory().unwrap();
        let sql = format!(
            "SELECT * FROM read_csv('{}', header = true, all_varchar = true, nullstr = '\\N', \
             quote = '\"', escape = '\"', delim = ',', allow_quoted_nulls = false, strict_mode = true)",
            csv.display()
        );
        let mut asked = read.prepare(&sql).unwrap();
        let mut found: Vec<Vec<Option<String>>> = Vec::new();
        let mut rows = asked.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let n = row.as_ref().column_count();
            found.push((0..n).map(|i| row.get(i).unwrap()).collect());
        }
        let mut was = file.printed(&format!("FROM {name}")).await;
        for value in was.iter_mut().flatten().flatten() {
            *value = value.replace('\0', "~");
            // Bytes that are the letters of hex are told from hex, in DuckDB's own way.
            if value == "0x00FF" {
                *value = "\\x30x00FF".into();
                let same = "SELECT '\\x30x00FF'::BLOB = '0x00FF'::BLOB";
                assert!(read.query_row(same, [], |row| row.get::<_, bool>(0)).unwrap());
            }
        }
        assert_eq!(found, was, "{name}");
    }
}

/// Each line of a JSON export is JSON, with numbers and booleans as themselves, digits and
/// all, and the rest as it's printed.
#[tokio::test(flavor = "multi_thread")]
async fn a_table_exported_as_json_is_json() {
    let file = File::of("f.duckdb", VALUES).await;
    let options = Options { format: Format::Json, json: JsonShape::Lines, ..Default::default() };
    for name in ["everything", "awkward"] {
        let text = file.exported(name, options.clone()).await;
        let printed = file.printed(&format!("FROM {name}")).await;
        assert_eq!(text.lines().count(), printed.len());
        let (_, shape) = file.table("main", name).await;
        for (line, printed) in text.lines().zip(&printed) {
            type Object = std::collections::BTreeMap<String, serde::de::IgnoredAny>;
            let object: Object = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
            assert_eq!(object.len(), shape.columns.len());
            for (column, printed) in shape.columns.iter().zip(printed) {
                let kind = Kind::of(&column.type_name, false);
                let value = match (kind, printed.as_deref()) {
                    (_, None) => "null".to_owned(),
                    (Kind::Number, Some(v)) if !["nan", "inf"].contains(&v) => {
                        // Its zero before the point is all that's added.
                        let all_fraction = v.trim_start_matches('-').starts_with('.');
                        if all_fraction { v.replacen('.', "0.", 1) } else { v.to_owned() }
                    }
                    (Kind::Bool | Kind::Json, Some(v)) => v.to_owned(),
                    (_, Some(v)) => serde_json::to_string(v).unwrap(),
                };
                let field = format!("{}: {value}", serde_json::to_string(&column.name).unwrap());
                assert!(line.contains(&field), "{field}\n{line}");
            }
        }
    }
}

/// What's exported is what the filter leaves, in the order it's shown, in a schema called
/// what the file is as anywhere else.
#[tokio::test(flavor = "multi_thread")]
async fn a_filtered_table_goes_as_it_s_shown() {
    let file = File::of(
        "sales.duckdb",
        "CREATE SCHEMA sales; CREATE TABLE sales.sales.orders AS \
         SELECT i AS id, 'o' || i AS name, [i, i + 1] AS lines FROM range(3000) t(i)",
    )
    .await;
    let (table, shape) = file.table("sales", "orders").await;
    let view =
        RowsView { filter: "list_contains(lines, 7) OR name ILIKE 'O299_'".into(), order: "id DESC".into() };
    let mut ids = Vec::new();
    let rows = Rows::Table { table: table.clone(), shape: shape.clone(), view, offset: 1, limit: Some(11) };
    export::read(&file.session.read_only(), &rows, &Stop::new(), |mut row| {
        ids.push(row[0].take().unwrap().text);
        Ok(())
    })
    .await
    .unwrap();
    let theirs: Vec<String> = (2990..2999).rev().chain([7, 6]).map(|i: i32| i.to_string()).collect();
    assert_eq!(ids, theirs);
    // And never one that acts.
    for filter in ["write_log('x') IS NULL", "id = 1; DROP TABLE sales.orders", "(FROM read_text('x')) = ''"]
    {
        let view = RowsView { filter: filter.into(), order: String::new() };
        let rows = Rows::Table { table: table.clone(), shape: shape.clone(), view, offset: 0, limit: None };
        let refused = export::read(&file.session.read_only(), &rows, &Stop::new(), |_| Ok(())).await;
        assert!(refused.is_err(), "{filter}");
    }
}

/// Every kind of query that reads can be run again for all its rows, and nothing else can.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_is_run_again_only_when_it_reads() {
    let file =
        File::of("f.duckdb", "CREATE TABLE t AS SELECT i AS a FROM range(5000) r(i); CREATE SEQUENCE s")
            .await;
    let bytes = std::fs::read(&file.path).unwrap();
    for (sql, rows) in [
        ("SELECT a FROM t;", 5000),
        ("FROM t", 5000),
        ("FROM t SELECT a WHERE a < 10", 10),
        ("WITH q AS (FROM t) SELECT * FROM q -- all of it", 5000),
        ("VALUES (1), (2)", 2),
        ("SUMMARIZE t", 1),
        ("DESCRIBE t", 1),
        ("SHOW TABLES", 1),
        ("PIVOT (SELECT 1 AS k, 2 AS v) ON k USING sum(v)", 1),
        ("PRAGMA table_info('t')", 1),
    ] {
        assert_eq!(file.printed(sql).await.len(), rows, "{sql}");
    }
    for sql in [
        "DELETE FROM t",
        "WITH q AS (SELECT 1) DELETE FROM t",
        "UPDATE t SET a = 1 RETURNING a",
        "SELECT nextval('s')",
        "SELECT * FROM query('SELECT 1')",
        "SELECT * FROM read_csv('/etc/passwd')",
        "FROM '/etc/passwd'",
        "COPY t TO '/tmp/ottosql-never.csv'",
        "EXPORT DATABASE '/tmp/ottosql-never'",
        "PRAGMA enable_profiling",
        "PRAGMA threads = 1",
        "SET threads = 1",
        "CHECKPOINT",
        "ATTACH ':memory:' AS m",
        "INSTALL httpfs",
        "EXPLAIN ANALYZE SELECT 1",
        "SELECT 1; SELECT 2",
        "CALL pragma_version()",
    ] {
        let rows = Rows::Query { sql: sql.into() };
        let refused = export::read(&file.session.read_only(), &rows, &Stop::new(), |_| Ok(())).await;
        assert!(refused.is_err(), "{sql}");
    }
    assert!(std::fs::read(&file.path).unwrap() == bytes);
}

// ---- Filters ------------------------------------------------------------------------------

/// A value picked in the grid finds its row, whatever its type, and the rows it's told from
/// don't have it: what the grid's menu offers is always SQL DuckDB takes.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_picked_in_the_grid_finds_its_row() {
    let file = File::of("f.duckdb", VALUES).await;
    let reader = file.session.read_only();
    let mut asked = 0;
    for name in ["everything", "awkward"] {
        let (table, shape) = file.table("main", name).await;
        let page = browse::page(&file.session, &table, &shape, 0, 10, None).await.unwrap();
        for (at, column) in shape.columns.iter().enumerate() {
            let of = FilterColumn::new(D, Can::of(D), column, None);
            for row in &page {
                let value = row[at].as_deref();
                if value.is_some_and(browse::is_cut) {
                    continue;
                }
                for (which, condition) in value_conditions(D, &of, value).into_iter().enumerate() {
                    let left = browse::count_rows(&reader, &table, &condition, &Stop::new()).await;
                    let left = left.unwrap_or_else(|f| panic!("{condition}: {}", f.message));
                    match which {
                        // A UNION's value is printed without saying which of its types it is.
                        0 if column.type_name.starts_with("UNION") => {}
                        0 => assert!(left > Some(0), "{} finds nothing: {condition}", column.type_name),
                        1 => assert!(left < Some(page.len() as u64), "{condition}"),
                        _ => {}
                    }
                    asked += 1;
                }
            }
        }
    }
    assert!(asked > 300, "{asked}");
}

/// A number the AI wrote beside a `FLOAT` finds its row, as one picked in the grid does.
#[tokio::test(flavor = "multi_thread")]
async fn a_number_the_ai_wrote_finds_its_rows() {
    let file = File::of("f.duckdb", &values::tests::parts("FLOAT", "DOUBLE").join(";")).await;
    let (table, _) = file.table("main", "ottosql_ai_parts").await;
    let reader = file.session.read_only();
    let wrong = values::tests::numbers_find_their_rows(&reader, table.schema.as_deref(), Can::of(D)).await;
    // Those equal to one written with a power: the others it reads as singles itself.
    assert_eq!(wrong, 2);
}

// ---- Plans --------------------------------------------------------------------------------

/// A plan is lines, a row each, none of them cut off, in a query tab, an export of one, and
/// what goes with a question to the AI.
#[tokio::test(flavor = "multi_thread")]
async fn a_plan_is_all_there_line_by_line() {
    let file =
        File::of("f.duckdb", "CREATE TABLE orders AS SELECT i AS id, i % 7 AS plan FROM range(100) t(i)")
            .await;
    let query = "SELECT a.plan, count(*) FROM orders a JOIN orders b USING (id) JOIN orders c USING (id) \
                 WHERE a.plan > 1 GROUP BY ALL ORDER BY 2 DESC LIMIT 5";
    let told = check::explain(&file.session, query).await.unwrap().text;
    assert!(told.chars().count() > 1500, "long enough to be cut: {told}");
    let lines: Vec<&str> = told.lines().collect();
    assert!(lines[0].starts_with('╭') && lines.last().unwrap().trim_start().starts_with('╰'), "{told}");
    assert_eq!(told.matches("orders").count(), 3, "every table's there: {told}");

    let conn = reading(&file.path);
    let shown = conn.run(&format!("EXPLAIN {query}"), None).unwrap();
    let rows: Vec<&str> = shown.rows.iter().map(|r| r[0].as_deref().unwrap()).collect();
    assert_eq!((shown.columns.len(), shown.total as usize), (1, lines.len()));
    assert_eq!(rows, lines);
    let some = conn.run(&format!("EXPLAIN {query}"), Some(4)).unwrap();
    assert_eq!((some.rows.len(), some.total), (4, shown.total));
    let out: Vec<_> =
        file.printed(&format!("explain {query}")).await.into_iter().map(|mut r| r.remove(0)).collect();
    assert_eq!(out, lines.iter().map(|l| Some((*l).to_owned())).collect::<Vec<_>>());
    // Run and timed, too, when that's what a person asks for.
    let timed = conn.run("EXPLAIN ANALYZE SELECT plan, sum(id) FROM orders GROUP BY plan", None).unwrap();
    assert!(timed.total > 5 && timed.columns.len() == 1, "{timed:?}");
}

// ---- For the AI ---------------------------------------------------------------------------

/// The AI is told of tables, columns, types and keys, and of no row: nor of an enum's values
/// when there are so many that they must have been made from rows.
#[tokio::test(flavor = "multi_thread")]
async fn the_ai_is_told_the_schema_and_never_a_row() {
    let file = File::of(
        "shop.duckdb",
        "CREATE TYPE mood AS ENUM ('happy', 'cross');
         CREATE TYPE town AS ENUM (SELECT 'town ' || i FROM range(9000) t(i));
         CREATE TABLE plans(id INTEGER PRIMARY KEY, name VARCHAR NOT NULL);
         CREATE TABLE people(id INTEGER PRIMARY KEY, name VARCHAR, feels mood, lives town,
             plan INTEGER REFERENCES plans(id), address STRUCT(city VARCHAR, zip VARCHAR));
         INSERT INTO plans VALUES (1, 'a secret plan');
         INSERT INTO people VALUES (1, 'secret person', 'happy', 'town 8', 1, {'city': 'secret city', 'zip': '0'});",
    )
    .await;
    let text = check::schema_text(&file.session, 100_000).await.unwrap();
    for told in [
        "DuckDB 2.",
        "people (table, about 1 rows)",
        "feels ENUM('happy', 'cross')",
        "address STRUCT(city VARCHAR, zip VARCHAR)",
        "name VARCHAR not null",
        "FOREIGN KEY (plan) REFERENCES",
        "lives ENUM(9000 values)",
    ] {
        assert!(text.contains(told), "{told}: {text}");
    }
    assert!(!text.contains("secret") && !text.contains("town 8"), "{text}");
    let (people, _) = file.table("main", "people").await;
    let keys = check::references(&file.session.read_only(), &people, 10_000).await.unwrap().text;
    assert!(keys.starts_with("plan references plans (id)\n  id INTEGER\n  name VARCHAR\n"), "{keys}");
}

/// A value the AI put in a filter is looked up, and one that's there offered in its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_no_row_holds_is_noticed() {
    let file = File::of(
        // Where every name of a table has to be told from the file's.
        "shop.duckdb",
        "CREATE SCHEMA shop;
         CREATE TYPE mood AS ENUM ('happy', 'cross', 'unsaid');
         CREATE TABLE shop.shop.plans(id INTEGER PRIMARY KEY, name VARCHAR);
         CREATE TABLE shop.shop.people(id INTEGER PRIMARY KEY, name VARCHAR, feels mood, plan INTEGER, tags VARCHAR[]);
         INSERT INTO shop.shop.plans VALUES (1, 'Starter'), (2, 'Scale');
         INSERT INTO shop.shop.people VALUES (1, 'Ada', 'happy', 1, ['a']), (2, 'Alan', 'cross', 2, ['b', 'c']);",
    )
    .await;
    let (people, _) = file.table("shop", "people").await;
    let reader = file.session.read_only();
    let asked = async |filter: &str| values::check(&reader, &people, "people", filter).await;
    for fine in [
        "name = 'Ada'",
        "feels = 'cross'",
        "lower(name) = lower('ADA')",
        "plan IN (SELECT id FROM shop.plans WHERE name = 'Scale')",
        // Not a comparison that's read for certain.
        "list_contains(tags, 'nope')",
        "name == 'nope'",
        "name IS NOT DISTINCT FROM 'nope'",
    ] {
        assert_eq!(asked(fine).await, None, "{fine}");
    }
    for (filter, says, stored, swapped) in [
        ("name = 'ada'", "No row in people has name 'ada', so this matches no rows.", "Ada", "name = 'Ada'"),
        // Not one of the enum's own, too.
        (
            "feels = 'furious'",
            "No row in people has feels 'furious', so this matches no rows.",
            "cross",
            "feels = 'cross'",
        ),
        (
            "feels <> 'unsaid'",
            "No row in people has feels 'unsaid', so this matches all 2 rows.",
            "happy",
            "feels <> 'happy'",
        ),
        (
            "plan IN (SELECT id FROM shop.plans WHERE lower(name) = 'pro')",
            "No row in shop.plans has name 'pro', so this matches no rows.",
            "Scale",
            "plan IN (SELECT id FROM shop.plans WHERE lower(name) = lower('Scale'))",
        ),
        (
            "name = 'Bob' AND list_contains(tags, 'a') AND date_diff('day', today(), today()) = 0",
            "No row in people has name 'Bob', so this matches no rows.",
            "Alan",
            "name = 'Alan' AND list_contains(tags, 'a') AND date_diff('day', today(), today()) = 0",
        ),
    ] {
        let warning = asked(filter).await.unwrap_or_else(|| panic!("{filter}: nothing said"));
        assert_eq!(warning.text, says);
        assert!(warning.stored.iter().any(|s| s == stored), "{filter}: {:?}", warning.stored);
        assert_eq!(warning.swapped(D, stored), swapped);
        let left = browse::count_rows(&reader, &people, swapped, &Stop::new()).await;
        assert!(left.is_ok(), "{swapped}: {left:?}");
    }
    // What acts isn't counted, nor what nobody here knows.
    for unknown in ["name = 'Bob' AND shop.mine(id) = 1", "name = 'Bob' OR (FROM query('SELECT 1')) = 1"] {
        assert_eq!(asked(unknown).await.unwrap().text, "No row in people has name 'Bob'.", "{unknown}");
    }
}

/// The count on a card for a change is DuckDB's, and only ever of what reads.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_is_counted_and_never_made() {
    let file =
        File::of("f.duckdb", "CREATE TABLE t AS SELECT i AS a FROM range(50) r(i); CREATE SEQUENCE s").await;
    let bytes = std::fs::read(&file.path).unwrap();
    let count = async |sql: &str| check::count(&file.session, sql).await;
    assert_eq!(count("SELECT count(*) FROM t WHERE a < 12;").await.unwrap(), 12);
    assert_eq!(count("WITH q AS (FROM t WHERE a > 45) SELECT count(*) FROM q").await.unwrap(), 4);
    for sql in [
        "DELETE FROM t",
        "WITH q AS (SELECT 1) DELETE FROM t",
        "SELECT count(*) FROM t; DELETE FROM t",
        "SELECT count(*) FROM query('DELETE FROM t')",
        "SELECT count(nextval('s'))",
        "SELECT count(*) FROM read_csv('/etc/passwd')",
        "SELECT count(*) FROM '/etc/passwd'",
        "COPY (SELECT count(*) FROM t) TO '/tmp/ottosql-never.csv'",
        "EXPLAIN ANALYZE DELETE FROM t",
    ] {
        assert!(count(sql).await.is_err(), "{sql}");
    }
    let plan = check::explain(&file.session, "DELETE FROM t WHERE a < 12").await;
    assert!(plan.is_ok() || plan.is_err_and(|f| f.message.contains("read-only")));
    assert!(std::fs::read(&file.path).unwrap() == bytes);
}
