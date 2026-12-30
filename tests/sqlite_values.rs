//! SQL written from a SQLite file loads back as what was in it, whatever its columns say they
//! hold: any column can have a number, text or bytes in any row. What came back is compared by
//! SQLite's own words for it, `typeof` and `quote`, and text by its bytes too.

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::*;
use egui::{Event, Key, Modifiers, OutputCommand, Role, Theme};
use egui_kittest::kittest::Queryable;
use ottosql::db::clause::RowsView;
use ottosql::db::stop::Stop;
use ottosql::db::{self, browse, export};
use ottosql::export::{Column, Format, Kind, Options, Writer};
use ottosql::model::{Driver, Environment};

const TYPES: [&str; 11] = [
    "INTEGER",
    "REAL",
    "TEXT",
    "BLOB",
    "NUMERIC",
    "BOOLEAN",
    "JSON",
    "DATE",
    "VARCHAR(5)",
    "DECIMAL(10,2)",
    "",
];

/// As SQL makes them.
const VALUES: [&str; 47] = [
    "NULL",
    "0",
    "1",
    "-5",
    "9223372036854775807",
    "-9223372036854775807 - 1",
    "1.5",
    "5.0",
    "-0.0",
    "19.99",
    "0.1 + 0.2",
    "1234567890123456789.0",
    "1e300",
    "5e-324",
    "9e999",
    "-9e999",
    "''",
    "' '",
    "'hello'",
    "'it''s'",
    "'a' || char(10) || 'b' || char(13) || 'c'",
    "'é 日本 🦆'",
    "'5'",
    "' 5 '",
    "'1e5'",
    "'0x10'",
    "'0xAB'",
    "'0x'",
    "'X''AB'''",
    "'NULL'",
    "'true'",
    "'t'",
    "'false'",
    "'Infinity'",
    "'[1, 2]'",
    "'back\\slash'",
    "'); DROP TABLE a; --'",
    // A zero character, which SQL text can't have written in it.
    "'a' || char(0) || 'b'",
    "char(0)",
    // Text that isn't UTF-8.
    "CAST(x'FF80' AS TEXT)",
    "CAST(x'61FF' AS TEXT)",
    "x''",
    "x'00'",
    "x'AB'",
    "x'FF80'",
    "x'68656C6C6F'",
    "zeroblob(3000)",
];

/// A new file with what `sql` makes in it.
fn file_with(dir: &Path, name: &str, sql: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::File::create(&path).unwrap();
    sqlite_run(&path, sql);
    path
}

/// Each of a table's values in SQLite's own words.
fn told(path: &Path, table: &str, columns: &[String]) -> Vec<String> {
    columns
        .iter()
        .flat_map(|c| {
            let of = format!(
                "SELECT '{c} ' || id || ': ' || typeof({c}) || ' ' || \
                 CASE typeof({c}) WHEN 'text' THEN hex({c}) WHEN 'real' THEN printf('%!.17g', {c}) \
                 ELSE quote({c}) END FROM {table} ORDER BY id"
            );
            sqlite_column(path, &of).into_iter().flatten()
        })
        .collect()
}

fn same(from: &[String], back: &[String], how: &str, sql: &str) {
    let wrong: Vec<String> =
        from.iter().zip(back).filter(|(a, b)| a != b).map(|(a, b)| format!("{a} came back {b}")).collect();
    let sql: String = sql.chars().take(3000).collect();
    assert!(wrong.is_empty(), "{how}: {} differ\n{}\n{sql}", wrong.len(), wrong.join("\n"));
    assert!(!from.is_empty() && from.len() == back.len(), "{how}: {} and {}", from.len(), back.len());
}

/// Rows read for an export, written in a format.
async fn written(path: &Path, rows: Option<&str>, table: &str, format: Format) -> String {
    let (session, _) = db::open(&file_connection(Driver::Sqlite, "values", path), None).await.unwrap();
    let info = browse::TableRef { schema: None, name: table.into(), is_view: false };
    let shape = browse::shape(&session, &info, None).await.unwrap();
    let column = |c: &browse::Column| Column::new(&c.name, Kind::of(&c.type_name, c.is_binary()));
    let columns = shape.columns.iter().map(column).collect();
    let options = Options { format, into: "a".into(), ..Options::default() };
    let mut out = Writer::new(Vec::new(), options, session.dialect(), columns).unwrap();
    let rows = match rows {
        Some(sql) => export::Rows::Query { sql: sql.into() },
        None => export::Rows::Table { table: info, shape, view: RowsView::default(), offset: 0, limit: None },
    };
    let reader = session.read_only();
    export::read(&reader, &rows, &Stop::new(), |row| {
        out.row(&row).unwrap();
        Ok(())
    })
    .await
    .unwrap_or_else(|f| panic!("{f:?}"));
    reader.close().await;
    String::from_utf8(out.finish().unwrap()).unwrap()
}

/// Every value in a column of every type.
fn everything() -> (String, String, Vec<String>) {
    let columns: Vec<String> = (0..TYPES.len()).map(|i| format!("c{i}")).collect();
    let defs: Vec<String> = columns.iter().zip(TYPES).map(|(c, t)| format!("{c} {t}")).collect();
    let make = format!("CREATE TABLE a (id INTEGER PRIMARY KEY, {});", defs.join(", "));
    let fill: String = VALUES
        .iter()
        .map(|v| format!("INSERT INTO a VALUES (NULL{});", format!(", {v}").repeat(11)))
        .collect();
    (make, fill, columns)
}

/// A whole table, and a query run again, as SQL.
#[test]
fn every_value_in_every_column_loads_back_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let (make, fill, columns) = everything();
    let path = file_with(dir.path(), "a.sqlite3", &format!("{make}{fill}"));
    let from = told(&path, "a", &columns);
    assert_eq!(from.len(), TYPES.len() * VALUES.len());
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (how, rows) in [("the table", None), ("a query", Some("SELECT * FROM a"))] {
        let sql = runtime.block_on(written(&path, rows, "a", Format::Sql));
        let copy = file_with(dir.path(), &format!("{}.sqlite3", how.len()), &make);
        sqlite_run(&copy, &sql);
        same(&from, &told(&copy, "a", &columns), how, &sql);
    }
}

/// A strict table has columns that take anything and leave it as it is.
#[test]
fn a_strict_table_s_any_loads_back_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let make = "CREATE TABLE a (id INTEGER PRIMARY KEY, loose ANY, body BLOB, words TEXT) STRICT;";
    let mut fill = "INSERT INTO a VALUES (1000, 1, x'AB', '0xAB'), (1001, '1', x'', '');".to_owned();
    for value in VALUES {
        fill.push_str(&format!("INSERT INTO a (loose) VALUES ({value});"));
    }
    let path = file_with(dir.path(), "a.sqlite3", &format!("{make}{fill}"));
    let columns = ["loose", "body", "words"].map(String::from);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let sql = runtime.block_on(written(&path, None, "a", Format::Sql));
    let copy = file_with(dir.path(), "copy.sqlite3", make);
    sqlite_run(&copy, &sql);
    same(&told(&path, "a", &columns), &told(&copy, "a", &columns), "strict", &sql);
}

/// What a query works out has no type to go by at all.
#[test]
fn what_a_query_works_out_is_written_as_what_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let make = "CREATE TABLE a (id INTEGER PRIMARY KEY, n, s, x, t, b, gone);";
    let fill = "INSERT INTO a (n) VALUES (1), (2), (3.5);";
    let path = file_with(dir.path(), "a.sqlite3", &format!("{make}{fill}"));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let query = "SELECT 1, count(*), sum(n), 0.1 * 3, '7' || '', x'0A' || x'', max(s) FROM a";
    let json = runtime.block_on(written(&path, Some(query), "a", Format::Json));
    let row = "\"id\": 1, \"n\": 3, \"s\": 6.5, \"x\": 0.30000000000000004, \"t\": \"7\", \"b\": \"\\n\", \"gone\": null";
    assert_eq!(json, format!("[\n  {{{row}}}\n]\n"));
    let sql = runtime.block_on(written(&path, Some(query), "a", Format::Sql));
    // Bytes put together are text to SQLite.
    let row = "(1, 3, 6.5, 0.30000000000000004, '7', '\n', NULL);\n";
    assert_eq!(
        sql,
        format!("INSERT INTO a (\"id\", \"n\", \"s\", \"x\", \"t\", \"b\", \"gone\") VALUES\n  {row}")
    );
}

/// The other formats have no way to say what's bytes. Numbers are whole in them, and in JSON
/// are numbers, whatever their column is for.
#[test]
fn the_other_formats_write_numbers_whole() {
    let dir = tempfile::tempdir().unwrap();
    let path = file_with(
        dir.path(),
        "a.sqlite3",
        "CREATE TABLE a (id INTEGER PRIMARY KEY, t TEXT, b BLOB, x REAL, loose);
         INSERT INTO a VALUES (1, x'DEAD', '0xAB', 0.1 + 0.2, 5), (2, '', x'', 1e300, 1.5),
                              (3, NULL, x'00FF', 9e999, 'five'), (4, 'X''AB''', NULL, 5.0, x'AB'),
                              (5, '5', 2.0 / 3, 1234567.8901234567, '5');",
    );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for (format, wanted) in [
        (
            Format::Csv,
            "id,t,b,x,loose\n1,0xDEAD,0xAB,0.30000000000000004,5\n2,\"\",0x,1.0e+300,1.5\n\
             3,,0x00FF,Inf,five\n4,X'AB',,5.0,0xAB\n5,5,0.6666666666666666,1234567.8901234567,5\n",
        ),
        (
            Format::Json,
            "[\n  {\"id\": 1, \"t\": \"0xDEAD\", \"b\": \"0xAB\", \"x\": 0.30000000000000004, \"loose\": 5},\n  \
             {\"id\": 2, \"t\": \"\", \"b\": \"0x\", \"x\": 1.0e+300, \"loose\": 1.5},\n  \
             {\"id\": 3, \"t\": null, \"b\": \"0x00FF\", \"x\": \"Inf\", \"loose\": \"five\"},\n  \
             {\"id\": 4, \"t\": \"X'AB'\", \"b\": null, \"x\": 5.0, \"loose\": \"0xAB\"},\n  \
             {\"id\": 5, \"t\": \"5\", \"b\": 0.6666666666666666, \"x\": 1234567.8901234567, \"loose\": \"5\"}\n]\n",
        ),
        (
            Format::Markdown,
            "| id | t | b | x | loose |\n|---:|---|---|---:|---|\n\
             | 1 | 0xDEAD | 0xAB | 0.30000000000000004 | 5 |\n| 2 |  | 0x | 1.0e+300 | 1.5 |\n\
             | 3 |  | 0x00FF | Inf | five |\n| 4 | X'AB' |  | 5.0 | 0xAB |\n\
             | 5 | 5 | 0.6666666666666666 | 1234567.8901234567 | 5 |\n",
        ),
    ] {
        for rows in [None, Some("SELECT * FROM a")] {
            assert_eq!(runtime.block_on(written(&path, rows, "a", format)), wanted, "{format:?}, {rows:?}");
        }
    }
}

// ---- In the app -----------------------------------------------------------------------------

/// One of everything the grid can show, each in columns that say something else.
const MIXED: &str =
    "CREATE TABLE mixed (id INTEGER PRIMARY KEY, t TEXT, b BLOB, yes BOOLEAN, n NUMERIC, loose);";
const FILLED: &str = "INSERT INTO mixed VALUES
    (1, x'DEADBEEF', '0xAB', 'true', 'abc', 5),
    (2, 'X''AB''', 'X''AB''', 'f', x'00', 1.5),
    (3, '', x'', 1, 12, '12'),
    (4, NULL, NULL, NULL, NULL, NULL),
    (5, '0x', 7, x'AB', 9e999, x'0102'),
    (6, 'X''', 19.99, 0, 9223372036854775807, 'it''s');";
/// Text that isn't UTF-8, and with a zero character.
const TEXT: &str = "INSERT INTO mixed (t, b, loose) VALUES
    (CAST(x'FF80' AS TEXT), 'a' || char(0) || 'b', CAST(x'61FF' AS TEXT));";
/// What a table's grid can't show whole.
const ODD: &str = "INSERT INTO mixed (t, b, loose) VALUES
    ('a number shown as 0.3', 'and as 1.23456789012346e+16', 0.1 + 0.2), ('', x'', 12345678901234567.0);";

fn columns() -> Vec<String> {
    ["t", "b", "yes", "n", "loose"].map(String::from).to_vec()
}

fn mixed(more: &str) -> (Fixture, PathBuf, WorkspaceApp) {
    let fx = Fixture::new();
    let db = file_with(fx.dir.path(), "mixed.sqlite3", &format!("{MIXED}{FILLED}{more}"));
    let mut app = workspace_sized(&db, Theme::Light, Environment::Local, 1.0, egui::vec2(1280.0, 800.0));
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "mixed").is_some()
    });
    (fx, db, app)
}

/// What a file of SQL makes of an empty `mixed`.
fn loaded(fx: &Fixture, sql: &str) -> Vec<String> {
    let copy = fx.dir.path().join("copy.sqlite3");
    let _ = std::fs::remove_file(&copy);
    file_with(fx.dir.path(), "copy.sqlite3", MIXED);
    sqlite_run(&copy, sql);
    told(&copy, "mixed", &columns())
}

fn copied(app: &mut WorkspaceApp) -> String {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        app.step();
        let text = app.output().platform_output.commands.iter().find_map(|c| match c {
            OutputCommand::CopyText(text) => Some(text.clone()),
            _ => None,
        });
        if let Some(text) = text {
            app.run_ok();
            return text;
        }
        assert!(Instant::now() < deadline, "nothing was copied");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Picks SQL in the export dialog, sees `preview` in it, and copies.
fn copy_as_sql(app: &mut WorkspaceApp, preview: &str) -> String {
    app.get_by_role_and_label(Role::RadioButton, "SQL").click();
    app.run_ok();
    wait_until(app, "the preview", |a| a.query_by_label_contains(preview).is_some());
    app.get_by_role_and_label(Role::Button, "Copy").click();
    copied(app)
}

fn selection_as_sql(app: &mut WorkspaceApp, on: &str) -> String {
    selection_as(app, "SQL INSERT", on)
}

/// Copies what's selected in the grid by its menu, opened on a cell showing `on`.
fn selection_as(app: &mut WorkspaceApp, format: &str, on: &str) -> String {
    let at = painted(app).into_iter().find(|(t, ..)| t == on).unwrap().2.center();
    app.event(Event::PointerMoved(at));
    app.run_ok();
    for pressed in [true, false] {
        let button = egui::PointerButton::Secondary;
        app.event(Event::PointerButton { pos: at, button, pressed, modifiers: Modifiers::NONE });
    }
    app.run_ok();
    app.get_by_role_and_label(Role::Button, "Copy as").click();
    app.run_ok();
    app.get_by_role_and_label(Role::Button, format).click();
    copied(app)
}

fn query(app: &mut WorkspaceApp, sql: &str) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::T);
    app.run_ok();
    app.get_by_label("SQL editor").focus();
    app.run_ok();
    app.event(Event::Text(sql.to_owned()));
    app.run_ok();
    app.key_press(Key::Escape);
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    wait_until(app, "the query's rows", |a| a.query_by_role_and_label(Role::Button, "Export…").is_some());
}

fn select_all(app: &mut WorkspaceApp, grid: &str) {
    app.get_by_role_and_label(Role::Grid, grid).focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.run_ok();
}

/// The table from the list, with five rows of it in the preview as they'll be written.
#[test]
fn a_table_copied_from_the_dialog_loads_back_as_it_was() {
    let (fx, db, mut app) = mixed(&format!("{TEXT}{ODD}"));
    app.get_by_role_and_label(Role::ListBoxOption, "mixed").click_secondary();
    app.run_ok();
    app.get_by_label("Export…").click();
    app.run_ok();
    wait_for(&mut app, "Export mixed");
    let sql = copy_as_sql(&mut app, "(1, X'DEADBEEF', '0xAB', 'true', 'abc', 5),");
    same(&told(&db, "mixed", &columns()), &loaded(&fx, &sql), "the table", &sql);
}

/// A query's rows as they were fetched; and read again, when one was too long to keep whole.
#[test]
fn a_query_s_rows_load_back_as_they_were() {
    let long = "INSERT INTO mixed (id, t, b) VALUES (1000, printf('%.*c', 5000, 'x'), zeroblob(5000));";
    let (fx, db, mut app) = mixed(&format!("{TEXT}{ODD}{long}"));
    let from = told(&db, "mixed", &columns());
    let preview = "(1, X'DEADBEEF', '0xAB', 'true', 'abc', 5),";
    let export = |app: &mut WorkspaceApp| {
        app.get_by_role_and_label(Role::Button, "Export…").click();
        app.run_ok();
        wait_for(app, "Export the result");
    };
    query(&mut app, "SELECT * FROM mixed WHERE id < 1000");
    export(&mut app);
    assert!(app.query_by_label("All 9 rows").is_some());
    let sql = copy_as_sql(&mut app, preview);
    let short: Vec<String> = from.iter().filter(|v| !v.contains(" 1000: ")).cloned().collect();
    assert_eq!(short.len(), from.len() - columns().len());
    same(&short, &loaded(&fx, &sql), "as fetched", &sql);

    query(&mut app, "SELECT * FROM mixed");
    export(&mut app);
    app.get_by_label("The 10 rows, read whole").click();
    app.run_ok();
    let sql = copy_as_sql(&mut app, preview);
    same(&from, &loaded(&fx, &sql), "read whole", &sql);
}

/// Copied out of the grids: a table's, and a query's.
#[test]
fn rows_copied_from_a_grid_load_back_as_they_were() {
    let (fx, db, mut app) = mixed(&format!("{TEXT}{ODD}"));
    let from = told(&db, "mixed", &columns());
    double_click(&mut app, Role::ListBoxOption, "mixed");
    wait_until(&mut app, "the grid", |a| {
        let s = a.state().stats();
        a.query_by_role_and_label(Role::Grid, "mixed").is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
    select_all(&mut app, "mixed");
    let sql = selection_as_sql(&mut app, "X'DEADBEEF'");
    same(&from, &loaded(&fx, &sql), "the table's grid", &sql);

    query(&mut app, "SELECT * FROM mixed");
    select_all(&mut app, "Query results");
    let sql = selection_as_sql(&mut app, "X'DEADBEEF'");
    same(&from, &loaded(&fx, &sql), "the query's grid", &sql);
}

/// The grids show 15 digits of a number, and copy it whole in every format, as a number.
#[test]
fn numbers_copied_from_a_grid_are_whole() {
    const NUMBERS: &str = "DELETE FROM mixed; INSERT INTO mixed (id, b, n, loose) VALUES
        (1, 2.0 / 3, 19.99, 0.1 + 0.2), (2, 12345678901234567.0, 7, 1234567.8901234567), (3, 0.25, 9e999, '0.3');";
    let (_fx, _db, mut app) = mixed(NUMBERS);
    double_click(&mut app, Role::ListBoxOption, "mixed");
    wait_until(&mut app, "the grid", |a| {
        let s = a.state().stats();
        a.query_by_role_and_label(Role::Grid, "mixed").is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
    for grid in ["mixed", "Query results"] {
        if grid != "mixed" {
            query(&mut app, "SELECT * FROM mixed");
        }
        select_all(&mut app, grid);
        let shown: Vec<String> = painted(&app).into_iter().map(|(text, ..)| text).collect();
        for cell in ["0.666666666666667", "1.23456789012346e+16", "0.3", "1234567.89012346"] {
            assert!(shown.iter().any(|t| t == cell), "{grid}: no {cell} in {shown:?}");
        }
        for (format, wanted) in [
            (
                "CSV",
                "id,t,b,yes,n,loose\n1,,0.6666666666666666,,19.99,0.30000000000000004\n\
                 2,,1.2345678901234568e16,,7,1234567.8901234567\n3,,0.25,,Inf,0.3\n",
            ),
            (
                "JSON",
                "[\n  {\"id\": 1, \"t\": null, \"b\": 0.6666666666666666, \"yes\": null, \
                 \"n\": 19.99, \"loose\": 0.30000000000000004},\n  \
                 {\"id\": 2, \"t\": null, \"b\": 1.2345678901234568e16, \"yes\": null, \"n\": 7, \"loose\": 1234567.8901234567},\n  \
                 {\"id\": 3, \"t\": null, \"b\": 0.25, \"yes\": null, \"n\": \"Inf\", \"loose\": \"0.3\"}\n]\n",
            ),
            (
                "Markdown",
                "| id | t | b | yes | n | loose |\n|---:|---|---|---|---:|---|\n\
                 | 1 |  | 0.6666666666666666 |  | 19.99 | 0.30000000000000004 |\n\
                 | 2 |  | 1.2345678901234568e16 |  | 7 | 1234567.8901234567 |\n| 3 |  | 0.25 |  | Inf | 0.3 |\n",
            ),
        ] {
            // A query's NUMERIC column isn't known for one, so it's not to the right.
            let wanted =
                if grid == "mixed" { wanted.into() } else { wanted.replace("|---:|---|\n", "|---|---|\n") };
            assert_eq!(selection_as(&mut app, format, "0.666666666666667"), wanted, "{grid}");
        }
    }
}

/// Presses ⌘D on the first row, and gives what the app says of it.
fn duplicate(app: &mut WorkspaceApp, table: &str) -> String {
    let said = |a: &WorkspaceApp| {
        painted(a).into_iter().map(|(t, ..)| t).find(|t| t.starts_with("Duplicated, but for "))
    };
    app.get_by_role_and_label(Role::Grid, table).focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowUp);
    // The structure is read alongside the rows, and a copy waits for it.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        app.key_press_modifiers(Modifiers::COMMAND, Key::D);
        app.run_ok();
        if let Some(said) = said(app) {
            return said;
        }
        assert!(Instant::now() < deadline, "no copy");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn commit(app: &mut WorkspaceApp) {
    let staged = |app: &WorkspaceApp| app.state().workspace.as_ref().unwrap().staged_edits();
    assert_eq!(staged(app), 1);
    app.key_press_modifiers(Modifiers::COMMAND, Key::S);
    wait_until(app, "the commit", |a| staged(a) == 0);
}

/// Every value in a column of every type, in one row: what's shown of it isn't what's copied.
#[test]
fn a_duplicated_row_has_the_same_values() {
    // The last is too long to be read whole, and so to be copied.
    let (_, values) = VALUES.split_last().unwrap();
    // The tests' fonts can't draw all of one.
    let values: Vec<&str> = values.iter().map(|v| if v.contains('日') { "'é'" } else { v }).collect();
    let made: Vec<(String, &str, &str)> = TYPES
        .iter()
        .enumerate()
        .flat_map(|(t, of)| {
            values.iter().enumerate().map(move |(v, value)| (format!("c{t}_{v}"), *of, *value))
        })
        .collect();
    let defs: Vec<String> = made.iter().map(|(name, of, _)| format!("{name} {of}")).collect();
    let row: Vec<&str> = made.iter().map(|(_, _, value)| *value).collect();
    let (_fx, db, mut app) = mixed(&format!(
        "CREATE TABLE wide (id INTEGER PRIMARY KEY, {}); INSERT INTO wide VALUES (1, {});",
        defs.join(", "),
        row.join(", ")
    ));
    double_click(&mut app, Role::ListBoxOption, "wide");
    wait_until(&mut app, "the grid", |a| {
        let s = a.state().stats();
        a.query_by_role_and_label(Role::Grid, "wide").is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
    assert_eq!(duplicate(&mut app, "wide"), "Duplicated, but for the key and the unique columns");
    app.key_press(Key::Escape);
    app.run_ok();
    commit(&mut app);
    let columns: Vec<String> = made.iter().map(|(name, ..)| name.clone()).collect();
    let told = told(&db, "wide", &columns);
    assert_eq!(told.len(), 2 * columns.len());
    let wrong: Vec<String> = told
        .chunks(2)
        .zip(&made)
        .filter(|(pair, _)| pair[0].split_once(": ").unwrap().1 != pair[1].split_once(": ").unwrap().1)
        .map(|(pair, (_, of, value))| format!("{value} in {of:?}: {} was copied as {}", pair[0], pair[1]))
        .collect();
    assert!(wrong.is_empty(), "{} differ\n{}", wrong.len(), wrong.join("\n"));
}

/// The new row shows what will be saved, and a cell opened there and left as it was changes
/// nothing: a copy starts with one open.
#[test]
fn a_duplicated_number_left_as_it_was_stays_that_number() {
    let (_fx, db, mut app) = mixed(
        "CREATE TABLE loose (id INTEGER PRIMARY KEY, a, b, c);
         INSERT INTO loose VALUES (1, 0.1 + 0.2, 7, 12345678901234567.0);",
    );
    double_click(&mut app, Role::ListBoxOption, "loose");
    wait_until(&mut app, "the grid", |a| {
        let s = a.state().stats();
        a.query_by_role_and_label(Role::Grid, "loose").is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
    let shows = |app: &WorkspaceApp, text: &str| painted(app).iter().any(|(t, ..)| t == text);
    let (rounded, whole) = ("1.23456789012346e+16", "1.2345678901234568e16");
    assert!(shows(&app, rounded) && !shows(&app, whole));
    duplicate(&mut app, "loose");
    app.key_press(Key::Enter);
    app.run_ok();
    assert!(shows(&app, rounded) && shows(&app, whole), "the row, and its copy");
    app.get_by_role_and_label(Role::Grid, "loose").focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowUp);
    app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowLeft);
    (0..2).for_each(|_| app.key_press(Key::ArrowRight));
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();
    commit(&mut app);
    let kept = told(&db, "loose", &["a", "b", "c"].map(String::from));
    assert_eq!(
        kept,
        [
            "a 1: real 0.30000000000000004",
            "a 2: real 0.30000000000000004",
            "b 1: integer 7",
            "b 2: integer 7",
            "c 1: real 12345678901234568.0",
            "c 2: real 12345678901234568.0",
        ]
    );
}

/// What's staged is copied as what committing it will make of it.
#[test]
fn staged_values_are_copied_as_they_ll_be() {
    let (fx, db, mut app) = mixed(TEXT);
    double_click(&mut app, Role::ListBoxOption, "mixed");
    wait_until(&mut app, "the grid", |a| {
        let s = a.state().stats();
        a.query_by_role_and_label(Role::Grid, "mixed").is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
    wait_for_structure(&mut app);
    let type_in = |app: &mut WorkspaceApp, down: usize, right: usize, text: &str| {
        app.get_by_role_and_label(Role::Grid, "mixed").focus();
        app.run_ok();
        app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowUp);
        app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowLeft);
        (0..down).for_each(|_| app.key_press(Key::ArrowDown));
        (0..right).for_each(|_| app.key_press(Key::ArrowRight));
        app.run_ok();
        app.key_press(Key::Enter);
        app.run_ok();
        app.key_press_modifiers(Modifiers::COMMAND, Key::A);
        app.event(Event::Text(text.into()));
        app.run_ok();
        app.key_press(Key::Enter);
        app.run_ok();
    };
    // Down the rows and across the columns: text that reads as bytes, as yes and as a number,
    // bytes where there are bytes, and a number for a column of them.
    for (down, right, text) in [
        (2, 1, "0xEF"),
        (0, 2, "0xEF"),
        (2, 2, "0xEF"),
        (2, 3, "true"),
        (1, 5, "42"),
        (0, 4, "42"),
        (2, 4, "1e3"),
        (4, 5, "0x0A"),
        (6, 1, "0xE9"),
        (6, 5, "0xC3A9"),
    ] {
        type_in(&mut app, down, right, text);
    }
    let staged = |app: &WorkspaceApp| app.state().workspace.as_ref().unwrap().staged_edits();
    assert_eq!(staged(&app), 10);
    select_all(&mut app, "mixed");
    let sql = selection_as_sql(&mut app, "X'DEADBEEF'");
    let copy = loaded(&fx, &sql);
    app.key_press_modifiers(Modifiers::COMMAND, Key::S);
    wait_until(&mut app, "the commit", |a| staged(a) == 0);
    let from = told(&db, "mixed", &columns());
    same(&from, &copy, "what was staged", &sql);
    for made in [
        "t 3: text 30784546",
        "b 1: blob X'EF'",
        "b 3: blob X'EF'",
        "yes 3: text 74727565",
        "loose 5: blob X'0A'",
        "loose 2: text 3432",
        "n 1: integer 42",
        "n 3: integer 1000",
    ] {
        assert!(from.iter().any(|v| v == made), "{made}\n{}", from.join("\n"));
    }
}
