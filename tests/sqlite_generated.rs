//! Columns SQLite works out itself (GENERATED ALWAYS AS, virtual or stored) are in the Data grid
//! like any other, and never written: not by typing, a copy of a row, or a file of SQL. Until
//! 26 Dec 2026 the grid left them out without a word (ISSUES-OTHERS.md, 2).

mod common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::*;
use egui::{Event, Key, Modifiers, OutputCommand, Role, Theme};
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::model::Environment;

/// One of each kind, among the others and at the end, with and without the long words for it.
const LINES: &str = "
CREATE TABLE lines (id INTEGER PRIMARY KEY, price INTEGER, qty INTEGER,
    total INTEGER GENERATED ALWAYS AS (price * qty) VIRTUAL, note TEXT,
    pieces TEXT AS (qty || ' pcs') STORED);
INSERT INTO lines (price, qty, note) VALUES (25, 4, 'first'), (10, 3, 'second');
CREATE TABLE orders (id INTEGER PRIMARY KEY, line_id INTEGER REFERENCES lines(id));
";

const NAMES: [&str; 6] = ["id", "price", "qty", "total", "note", "pieces"];

fn lines(theme: Theme, scale: f32) -> (Fixture, PathBuf, WorkspaceApp) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("lines.sqlite3");
    sql_on_file(&db, LINES);
    let mut app = workspace_sized(&db, theme, Environment::Local, scale, egui::vec2(1280.0, 800.0));
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "lines").is_some()
    });
    double_click(&mut app, Role::ListBoxOption, "lines");
    wait_until(&mut app, "the grid", |a| {
        let s = a.state().stats();
        a.query_by_role_and_label(Role::Grid, "lines").is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
    wait_for_structure(&mut app);
    (fx, db, app)
}

fn drawn(app: &WorkspaceApp) -> Vec<String> {
    painted(app).into_iter().map(|(text, ..)| text).collect()
}

fn says(app: &WorkspaceApp, text: &str) -> bool {
    drawn(app).iter().any(|t| t.contains(text))
}

fn staged(app: &WorkspaceApp) -> usize {
    app.state().workspace.as_ref().unwrap().staged_edits()
}

/// Goes to a cell, counting from the top left.
fn go(app: &mut WorkspaceApp, down: usize, right: usize) {
    app.get_by_role_and_label(Role::Grid, "lines").focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowUp);
    app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowLeft);
    for _ in 0..down {
        app.key_press(Key::ArrowDown);
    }
    for _ in 0..right {
        app.key_press(Key::ArrowRight);
    }
    app.run_ok();
}

fn type_in(app: &mut WorkspaceApp, text: &str) {
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text(text.to_owned()));
    app.key_press(Key::Enter);
    app.run_ok();
}

fn commit(app: &mut WorkspaceApp) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::S);
    wait_until(app, "the commit", |a| staged(a) == 0);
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

/// Copies what's selected in the grid by its menu, opened on a cell showing `on`.
fn selection_as(app: &mut WorkspaceApp, format: &str, on: &str) {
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
}

/// Everything in `lines`, as SQLite has it.
fn told(db: &Path) -> Vec<String> {
    let each = NAMES.map(|c| format!("ifnull({c}, 'NULL')")).join(" || '|' || ");
    sqlite_column(db, &format!("SELECT {each} FROM lines ORDER BY id")).into_iter().flatten().collect()
}

#[test]
fn they_are_in_the_grid_in_their_place_and_follow_the_others() {
    let (_fx, db, mut app) = lines(Theme::Light, 1.0);
    let drawn = drawn(&app);
    let places: Vec<usize> = NAMES
        .iter()
        .map(|name| {
            drawn
                .iter()
                .position(|t| *t == format!("{name}INTEGER") || *t == format!("{name}TEXT"))
                .unwrap_or_else(|| panic!("no {name}: {drawn:?}"))
        })
        .collect();
    assert!(places.is_sorted(), "{drawn:?}");
    for value in ["100", "30", "4 pcs", "3 pcs"] {
        assert!(drawn.iter().any(|t| t == value), "no {value}: {drawn:?}");
    }

    // Not one can be typed in, pasted over or set to NULL, and it says why.
    for (right, name) in [(3, "total"), (5, "pieces")] {
        go(&mut app, 0, right);
        app.key_press(Key::Enter);
        app.run_ok();
        assert!(says(&app, &format!("{name} is computed by the database.")), "{name}");
        app.event(Event::Paste("7".into()));
        app.run_ok();
        assert_eq!(staged(&app), 0, "{name}");
    }

    // What it's worked out from can, and the row is read again after.
    go(&mut app, 0, 2);
    type_in(&mut app, "6");
    assert_eq!(staged(&app), 1);
    commit(&mut app);
    wait_until(&mut app, "what follows from it", |a| says(a, "6 pcs") && says(a, "150"));
    assert_eq!(told(&db), ["1|25|6|150|first|6 pcs", "2|10|3|30|second|3 pcs"]);
}

/// A copy of a row, and a new one, leave them to SQLite.
#[test]
fn a_new_row_leaves_them_to_sqlite() {
    let (_fx, db, mut app) = lines(Theme::Light, 1.0);
    go(&mut app, 0, 1);
    app.key_press_modifiers(Modifiers::COMMAND, Key::D);
    app.run_ok();
    assert!(says(&app, "Duplicated, but for the key"), "{:?}", drawn(&app));
    app.key_press(Key::Escape);
    app.run_ok();
    commit(&mut app);
    assert_eq!(told(&db).last().unwrap(), "3|25|4|100|first|4 pcs");

    go(&mut app, 0, 0);
    app.key_press_modifiers(Modifiers::COMMAND, Key::I);
    app.run_ok();
    app.key_press(Key::Escape);
    go(&mut app, 0, 2);
    type_in(&mut app, "9");
    commit(&mut app);
    assert_eq!(told(&db).last().unwrap(), "4|NULL|9|NULL|NULL|9 pcs");
}

/// SQL written from the table loads back: its INSERTs leave them out, as SQLite takes no value
/// for one. The other formats have them.
#[test]
fn a_file_of_sql_leaves_them_out_and_loads_back() {
    let (fx, db, mut app) = lines(Theme::Light, 1.0);
    app.get_by_role_and_label(Role::ListBoxOption, "lines").click_secondary();
    app.run_ok();
    app.get_by_label("Export…").click();
    app.run_ok();
    wait_for(&mut app, "Export lines");
    wait_until(&mut app, "the CSV", |a| {
        a.query_by_label_contains("id,price,qty,total,note,pieces").is_some()
    });
    app.get_by_role_and_label(Role::RadioButton, "SQL").click();
    app.run_ok();
    app.get_by_label("Start with CREATE TABLE").click();
    app.run_ok();
    wait_until(&mut app, "the preview", |a| a.query_by_label_contains("(1, 25, 4, 'first'),").is_some());
    // It's grey until the table's own SQL has been read.
    wait_until(&mut app, "Copy", |a| {
        !a.get_by_role_and_label(Role::Button, "Copy").accesskit_node().is_disabled()
    });
    app.get_by_role_and_label(Role::Button, "Copy").click();
    let sql = copied(&mut app);
    assert!(sql.contains("INSERT INTO \"lines\" (\"id\", \"price\", \"qty\", \"note\") VALUES\n"), "{sql}");

    let copy = fx.dir.path().join("copy.sqlite3");
    // An empty file is an empty SQLite database.
    std::fs::File::create(&copy).unwrap();
    sqlite_run(&copy, &sql);
    assert_eq!(told(&copy), told(&db));
}

/// Copied from the grid as INSERTs, the same, and it says so; the other formats have them.
#[test]
fn copied_as_inserts_they_re_left_out_and_it_says_so() {
    let (_fx, _db, mut app) = lines(Theme::Light, 1.0);
    go(&mut app, 0, 0);
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.run_ok();
    selection_as(&mut app, "SQL INSERT", "first");
    let sql = copied(&mut app);
    let into = "INSERT INTO \"lines\" (\"id\", \"price\", \"qty\", \"note\") VALUES";
    assert_eq!(sql, format!("{into}\n  (1, 25, 4, 'first'),\n  (2, 10, 3, 'second');\n"));
    let said = "Copied 2 rows as SQL · without total and pieces, which the database computes";
    assert!(says(&app, said), "{:?}", drawn(&app));
    selection_as(&mut app, "CSV", "first");
    assert!(copied(&mut app).starts_with("id,price,qty,total,note,pieces\n1,25,4,100,first,4 pcs\n"));

    // One alone leaves nothing to insert.
    go(&mut app, 0, 3);
    selection_as(&mut app, "SQL INSERT", "100");
    app.run_ok();
    assert!(says(&app, "Nothing copied: the database computes total, so an INSERT can't set it"));
}

/// The Where bar and a click on the header take them as any other column.
#[test]
fn they_can_be_sorted_and_filtered_by() {
    let (_fx, db, _app) = lines(Theme::Light, 1.0);
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        use ottosql::db::{self, browse, clause::RowsView};
        let config = file_connection(ottosql::model::Driver::Sqlite, "lines", &db);
        let (session, _) = db::open(&config, None).await.unwrap();
        let table = browse::TableRef { schema: None, name: "lines".into(), is_view: false };
        let shape = browse::shape(&session, &table, None).await.unwrap();
        let types: Vec<_> = shape.columns.iter().map(|c| (c.name.as_str(), c.type_name.as_str())).collect();
        assert_eq!((types[3], types[5]), (("total", "INTEGER"), ("pieces", "TEXT")), "as Structure has them");
        let view = RowsView { filter: "total > 20 AND pieces LIKE '%pcs'".into(), order: "total".into() };
        let reader = session.read_only();
        let rows = browse::filtered_page(&reader, &table, &shape, &view, 0, 10, None).await.unwrap();
        reader.close().await;
        let ids: Vec<_> = rows.iter().map(|row| row[0].as_deref().unwrap()).collect();
        assert_eq!(ids, ["2", "1"]);
        session.close().await;
    });
}

/// A full-text table's hidden columns stay hidden: they're for asking, and have no values.
#[test]
fn a_virtual_table_s_hidden_columns_stay_hidden() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("words.sqlite3");
    sql_on_file(
        &db,
        "CREATE VIRTUAL TABLE words USING fts5(title, body); INSERT INTO words VALUES ('a', 'b');",
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        use ottosql::db::{self, browse};
        let config = file_connection(ottosql::model::Driver::Sqlite, "words", &db);
        let (session, _) = db::open(&config, None).await.unwrap();
        let table = browse::TableRef { schema: None, name: "words".into(), is_view: false };
        let names: Vec<_> =
            browse::columns(&session, &table).await.unwrap().into_iter().map(|c| c.name).collect();
        assert_eq!(names, ["title", "body"]);
        session.close().await;
    });
}

/// One added to rows it can't be worked out for: SQLite refuses to read them, and its words are
/// shown.
#[test]
fn one_that_fails_says_so() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("bad.sqlite3");
    sql_on_file(
        &db,
        "CREATE TABLE bad (id INTEGER PRIMARY KEY, data TEXT);
         INSERT INTO bad (data) VALUES ('not json');
         ALTER TABLE bad ADD COLUMN name TEXT AS (json_extract(data, '$.name'));",
    );
    let mut app = workspace_on(&db, Theme::Light);
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "bad").is_some()
    });
    double_click(&mut app, Role::ListBoxOption, "bad");
    wait_until(&mut app, "why", |a| says(a, "malformed JSON"));
}

/// The cards in Relations name every column too.
#[test]
fn relations_have_them() {
    let (_fx, _db, mut app) = lines(Theme::Light, 1.0);
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::D);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::D);
    wait_until(&mut app, "Relations", |a| {
        a.state().workspace.as_ref().unwrap().relations_shown().is_some_and(|s| s.middle == "lines")
    });
    wait_until(&mut app, "its card's columns", |a| says(a, "price"));
    assert!(says(&app, "total") && says(&app, "pieces"), "{:?}", drawn(&app));
}

/// For a look at it.
#[test]
fn render_generated_columns() {
    let Some(out) = render_dir() else { return };
    let (_fx, _db, mut app) = lines(Theme::Light, 2.0);
    go(&mut app, 0, 3);
    app.key_press(Key::Enter);
    app.run_ok();
    app.render().unwrap().save(out.join("sqlite-generated-light.png")).unwrap();
}
