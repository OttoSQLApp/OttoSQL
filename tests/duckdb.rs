//! A DuckDB file in the app: its form (design/duckdb-form.html), what's said when it
//! won't open, and a window on one, opened to read or to change its rows (its tables are
//! tests/duckdb_tables.rs). What the database layer does is in tests/every_database.rs and
//! beside the driver.
//!
//! Set `OTTOSQL_RENDER_DIR=/some/dir` as well to write PNGs.

mod common;

use std::path::{Path, PathBuf};

use common::fake_ai::*;
use common::importing::{button_enabled, checked, file, import_into, next};
use common::*;
use egui::{Event, Key, Modifiers, Role, Theme};
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::library::Library;
use ottosql::menu::Command;
use ottosql::model::{Driver, Environment};

const SAYS: &str = "This connection is read-only. Untick Read-only in Connections to edit.";

/// A shop as DuckDB's people have one: kinds of value of its own, two schemas, a macro.
const SALES: &str = "
CREATE TYPE mood AS ENUM ('happy', 'so-so', 'cross');
CREATE TABLE plans (
    id INTEGER PRIMARY KEY,
    name VARCHAR NOT NULL UNIQUE,
    monthly_price DECIMAL(10, 2) NOT NULL CHECK (monthly_price > 0),
    seats INTEGER
);
CREATE TABLE customers (
    id INTEGER PRIMARY KEY,
    email VARCHAR NOT NULL,
    name VARCHAR NOT NULL,
    plan VARCHAR NOT NULL REFERENCES plans (name),
    signed_up DATE NOT NULL DEFAULT current_date,
    feels mood,
    tags VARCHAR[],
    address STRUCT(city VARCHAR, country VARCHAR)
);
CREATE INDEX customers_plan_idx ON customers (plan);
CREATE TABLE empty_one (id INTEGER PRIMARY KEY);
CREATE VIEW happy_customers AS SELECT id, name FROM customers WHERE feels = 'happy';
CREATE MACRO with_tax(price) AS price * 1.2;
CREATE SCHEMA archive;
CREATE TABLE archive.old_orders (id INTEGER PRIMARY KEY, total DECIMAL(10, 2));
INSERT INTO plans VALUES (1, 'starter', 49, 3), (2, 'growth', 149, 10), (3, 'scale', 499, NULL);
INSERT INTO customers VALUES
    (1, 'grace@mail.dev', 'Grace Hopper', 'scale', '2026-01-04', 'happy', ['early', 'navy'],
        {'city': 'New York', 'country': 'US'}),
    (2, 'alan@corp.io', 'Alan Turing', 'growth', '2026-02-11', 'so-so', [], {'city': 'London', 'country': 'GB'}),
    (3, 'ada@engine.org', 'Ada Lovelace', 'starter', '2026-03-09', NULL, NULL, NULL);
INSERT INTO archive.old_orders VALUES (1, 12.50), (2, 99.99);
";

fn duck_file(path: &Path) {
    duckdb_file(path, SALES);
}

/// What Structure offers to do to plans.
const OFFERS: [&str; 9] = [
    "Add a column",
    "Add an index",
    "Drop monthly_price",
    "Drop name",
    "Drop seats",
    "Edit id",
    "Edit monthly_price",
    "Edit name",
    "Edit seats",
];

/// The sales file, in a window of `size`; `change`: with Read-only unticked.
fn sales_in(change: bool, theme: Theme, scale: f32, size: egui::Vec2) -> (Fixture, PathBuf, WorkspaceApp) {
    let (fx, db) = sales_file();
    let app = window_on(&db, change, theme, scale, size);
    (fx, db, app)
}

fn sales_file() -> (Fixture, PathBuf) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("sales.duckdb");
    duck_file(&db);
    (fx, db)
}

fn window_on(db: &Path, change: bool, theme: Theme, scale: f32, size: egui::Vec2) -> WorkspaceApp {
    let mut config = file_connection(Driver::Duckdb, "sales", db);
    config.file.allow_changes = change;
    let mut app = workspace_with(config, None, theme, scale, size);
    wait_until(&mut app, "the tables list", |a| listed(a, "plans"));
    app
}

fn workspace_on_duck(db: &Path) -> WorkspaceApp {
    let config = file_connection(Driver::Duckdb, "sales", db);
    workspace_with(config, None, Theme::Light, 1.0, egui::vec2(1280.0, 800.0))
}

fn sales() -> (Fixture, PathBuf, WorkspaceApp) {
    sales_in(false, Theme::Light, 1.0, egui::vec2(1280.0, 800.0))
}

fn sales_to_change() -> (Fixture, PathBuf, WorkspaceApp) {
    sales_in(true, Theme::Light, 1.0, egui::vec2(1280.0, 800.0))
}

/// Connections, with the sales file saved as `sales`.
fn app_with_sales() -> (Fixture, PathBuf, App) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("sales.duckdb");
    duck_file(&db);
    fx.seed(&[file_connection(Driver::Duckdb, "sales", &db)]);
    let app = fx.harness(Theme::Light);
    (fx, db, app)
}

fn listed<S>(app: &egui_kittest::Harness<'_, S>, table: &str) -> bool {
    app.query_by_role_and_label(Role::ListBoxOption, table).is_some()
}

fn said<S>(app: &egui_kittest::Harness<'_, S>, text: &str) -> bool {
    painted(app).iter().any(|(t, ..)| t.contains(text))
}

/// Opens a table and gives its grid focus, its structure read too.
fn open(app: &mut WorkspaceApp, table: &str) {
    double_click(app, Role::ListBoxOption, table);
    wait_until(app, "the grid", |a| {
        let s = a.state().stats();
        a.query_by_role(Role::Grid).is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
    wait_for_structure(app);
    app.get_by_role(Role::Grid).focus();
    app.run_ok();
}

fn to_structure(app: &mut WorkspaceApp) {
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::D);
    app.run_ok();
    wait_until(app, "the structure", |a| said(a, "COLUMNS"));
}

/// Runs `sql` in a new query tab, until `shows` is drawn.
fn run(app: &mut WorkspaceApp, sql: &str, shows: &str) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::T);
    app.run_ok();
    app.event(Event::Text(sql.into()));
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    wait_until(app, shows, |a| said(a, shows));
}

fn staged(app: &WorkspaceApp) -> usize {
    app.state().workspace.as_ref().unwrap().staged_edits()
}

fn pick_driver(app: &mut App, label: &str) {
    app.get_by_label("Driver").click();
    app.run_ok();
    app.get_by_label(label).click();
    app.run_ok();
}

fn ticked(app: &App, label: &str) -> bool {
    let toggled = app.get_by_role_and_label(Role::CheckBox, label).accesskit_node().toggled();
    toggled == Some(egui::accesskit::Toggled::True)
}

// ---- The form ---------------------------------------------------------------------

#[test]
fn the_form_asks_for_a_file_and_opens_it_to_read_unless_told() {
    let fx = Fixture::new();
    let mut app = fx.harness(Theme::Light);
    pick_driver(&mut app, "DuckDB");
    assert_eq!(app.get_by_label("Driver").value().as_deref(), Some("DuckDB"));
    assert!(app.query_by_label("Database file").is_some());
    for gone in ["Host", "User", "Connect over SSH", "Foreign keys ON"] {
        assert!(app.query_by_label(gone).is_none(), "{gone}");
    }
    assert!(!said(&app, "nothing is created"));
    // Ticked until it's unticked, and what either means for other programs is under it, in
    // the same place.
    let (read, change) = (
        "other programs can read it meanwhile, but not change it",
        "while it's open here, no other program can open it",
    );
    let mut at = None;
    for (is, says, not) in [(true, read, change), (false, change, read), (true, read, change)] {
        assert_eq!(ticked(&app, "Read-only"), is);
        assert!(!said(&app, not), "{not}");
        let note = painted(&app).into_iter().find(|(t, ..)| t == says).expect(says).2;
        assert_eq!(*at.get_or_insert(note.min), note.min, "it moved");
        app.get_by_role_and_label(Role::CheckBox, "Read-only").click();
        app.run_ok();
    }
}

/// Each keeps its own box, and neither the file nor anything on the page moves.
#[test]
fn switching_between_sqlite_and_duckdb_loses_and_moves_nothing() {
    let fx = Fixture::new();
    let mut app = fx.harness(Theme::Light);
    pick_driver(&mut app, "SQLite");
    type_into(&mut app, "Database file", "~/shop.db");
    let places = |app: &App| {
        let words = ["Database file", "Browse…", "Read-only", "ENVIRONMENT", "LOCAL"];
        words.map(|w| painted(app).into_iter().find(|(t, ..)| t == w).unwrap_or_else(|| panic!("{w}")).2)
    };
    let before = places(&app);
    assert!(!ticked(&app, "Read-only"));
    for read_only in [false, true] {
        if read_only {
            app.get_by_role_and_label(Role::CheckBox, "Read-only").click();
            app.run_ok();
        }
        pick_driver(&mut app, "DuckDB");
        // Unticked the first time, it's so when it's come back to.
        assert_eq!(ticked(&app, "Read-only"), !read_only, "DuckDB's box is as it was left");
        if !read_only {
            app.get_by_role_and_label(Role::CheckBox, "Read-only").click();
            app.run_ok();
        }
        assert_eq!(app.get_by_label("Database file").value().as_deref(), Some("~/shop.db"));
        assert_eq!(places(&app), before, "something moved");
        pick_driver(&mut app, "SQLite");
        assert_eq!(ticked(&app, "Read-only"), read_only, "SQLite's box is as it was left");
        assert!(ticked(&app, "Foreign keys ON"));
        assert_eq!(app.get_by_label("Database file").value().as_deref(), Some("~/shop.db"));
    }
}

#[test]
fn test_connection_says_what_it_is() {
    let (_fx, db, mut app) = app_with_sales();
    let before = std::fs::read(&db).unwrap();
    app.get_by_label("Test connection").click();
    wait_until(&mut app, "what was found", |a| said(a, "Opened sales.duckdb · DuckDB 2.0.1 · 4 tables"));
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

/// A new connection from nothing, saved, and connected: what's kept is that it's DuckDB's
/// and its file, and it's opened read-only.
#[test]
fn a_new_connection_is_kept_and_connects() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("sales.duckdb");
    duck_file(&db);
    let mut app = fx.harness(Theme::Light);
    pick_driver(&mut app, "DuckDB");
    type_into(&mut app, "Database file", &db.display().to_string());
    app.get_by_label("Connect").click();
    wait_until(&mut app, "the workspace", |a| a.state().window_count() == 1 && listed(a, "plans"));
    assert!(said(&app, "Read-only"));
    let (library, warning) = Library::load(fx.library_path());
    assert!(warning.is_none());
    let [saved] = library.connections() else { panic!("one") };
    assert_eq!((saved.driver, saved.name.as_str()), (Driver::Duckdb, "sales.duckdb"));
    assert_eq!(saved.file.path, db.display().to_string());
    assert!(saved.opens_read_only());
}

/// Unticked, it's kept so and opened to change: no other program can even read it, and it
/// opens the same way at the next launch.
#[test]
fn unticked_it_s_opened_to_change_and_stays_so() {
    let (fx, db, app) = app_with_sales();
    drop(app);
    let mut app = fx.reopening();
    assert!(ticked(&app, "Read-only"));
    app.get_by_role_and_label(Role::CheckBox, "Read-only").click();
    app.run_ok();
    app.get_by_label("Connect").click();
    wait_until(&mut app, "the workspace", |a| a.state().window_count() == 1 && listed(a, "plans"));
    assert!(!said(&app, "Read-only"), "nothing in the toolbar says so");
    let (library, _) = Library::load(fx.library_path());
    assert!(!library.connections()[0].opens_read_only());
    assert!(!others_can_change(&db));
    double_click(&mut app, Role::ListBoxOption, "plans");
    wait_until(&mut app, "its rows", |a| said(a, "starter") && a.query_by_label("Insert").is_some());
    wait_until(&mut app, "saved", |_| fx.saved_windows().windows.iter().any(|w| !w.tabs.is_empty()));
    drop(app);
    let mut app = fx.reopening();
    wait_until(&mut app, "its rows again", |a| a.state().window_count() == 1 && said(a, "starter"));
    assert!(!said(&app, "Read-only") && app.query_by_label("Insert").is_some());
}

/// The way round someone would go: connected read-only, they want to change something, so
/// they disconnect, untick the box and connect again, in the one window; and back.
#[test]
fn one_window_goes_from_reading_to_changing_and_back() {
    let (_fx, _db, mut app) = app_with_sales();
    let ctx = app.ctx.clone();
    for read_only in [true, false, true, false] {
        app.get_by_label("Connect").click();
        wait_until(&mut app, "the workspace", |a| a.state().window_count() == 1 && listed(a, "plans"));
        assert_eq!(said(&app, "Read-only"), read_only);
        double_click(&mut app, Role::ListBoxOption, "plans");
        wait_until(&mut app, "its rows", |a| said(a, "starter"));
        app.state_mut().menu_command(Command::Disconnect, egui::ViewportId::ROOT, &ctx);
        wait_until(&mut app, "the form", |a| a.query_by_label("Database file").is_some());
        assert_eq!(ticked(&app, "Read-only"), read_only);
        app.get_by_role_and_label(Role::CheckBox, "Read-only").click();
        app.run_ok();
    }
}

// ---- When it won't open -----------------------------------------------------------

/// Both are often called `.db`: picked as the wrong one, each says which it is; and
/// picking that opens it.
#[test]
fn a_file_of_the_other_kind_says_which_it_is() {
    let fx = Fixture::new();
    let (duck, lite) = (fx.dir.path().join("duck.db"), fx.dir.path().join("lite.db"));
    duck_file(&duck);
    sqlite_file(&lite);
    let mut app = fx.harness(Theme::Light);
    for (wrong, right, path, says, pick) in [
        ("SQLite", "DuckDB", &duck, "duck.db isn't a SQLite database", "It's a DuckDB file: pick DuckDB"),
        ("DuckDB", "SQLite", &lite, "lite.db isn't a DuckDB file", "It's a SQLite database: pick SQLite"),
    ] {
        let before = std::fs::read(path).unwrap();
        pick_driver(&mut app, wrong);
        set_text(&mut app, "Database file", &path.display().to_string());
        app.get_by_label("Test connection").click();
        wait_until(&mut app, says, |a| said(a, says));
        assert!(said(&app, pick), "{pick}");
        pick_driver(&mut app, right);
        assert!(!said(&app, says), "it was about the other one");
        app.get_by_label("Test connection").click();
        wait_until(&mut app, "it opens", |a| said(a, "Opened ") && said(a, right));
        assert_eq!(std::fs::read(path).unwrap(), before);
    }
}

#[test]
fn what_isn_t_a_duckdb_file_is_left_as_it_is() {
    let fx = Fixture::new();
    let mut app = fx.harness(Theme::Light);
    pick_driver(&mut app, "DuckDB");
    for (name, holds, says) in [
        ("empty.duckdb", Some(""), "It's empty."),
        ("notes.duckdb", Some("only some notes, about ducks"), "Check that it's the file you meant."),
        ("missing.duckdb", None, "No DuckDB file at"),
    ] {
        let path = fx.dir.path().join(name);
        if let Some(holds) = holds {
            std::fs::write(&path, holds).unwrap();
        }
        set_text(&mut app, "Database file", &path.display().to_string());
        app.get_by_label("Connect").click();
        wait_until(&mut app, says, |a| said(a, says));
        assert_eq!(app.state().window_count(), 0);
        assert_eq!(std::fs::read_to_string(&path).ok().as_deref(), holds, "{name}");
    }
}

/// Not a test but another program, when [`another_program`] runs it: it opens the file to
/// change it, says whether it could, and keeps it until it's told to go.
#[test]
fn the_other_program() {
    let Some(path) = std::env::var_os("OTTOSQL_OTHER_PATH") else { return };
    let held = duckdb::Connection::open(path);
    println!("OTHER: {}", if held.is_ok() { "has it" } else { "kept out" });
    let _ = std::io::stdin().read_line(&mut String::new());
}

/// Another program that opens `path` to change it, and whether it could.
fn another_program(path: &Path) -> (std::process::Child, bool) {
    use std::io::{BufRead as _, BufReader};
    use std::process::{Command, Stdio};
    let mut other = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "the_other_program", "--nocapture"])
        .env("OTTOSQL_OTHER_PATH", path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(other.stdout.as_mut().unwrap()).lines().map(Result::unwrap);
    let said = lines.find(|l| l.contains("OTHER: ")).unwrap();
    (other, said.contains("has it"))
}

/// Whether another program could change the file now.
fn others_can_change(path: &Path) -> bool {
    let (mut other, could) = another_program(path);
    drop(other.stdin.take());
    other.wait().unwrap();
    could
}

#[test]
fn one_open_in_another_program_says_which() {
    let (_fx, db, mut app) = app_with_sales();
    let (mut other, has_it) = another_program(&db);
    assert!(has_it);
    app.get_by_label("Connect").click();
    wait_until(&mut app, "who has it", |a| said(a, "sales.duckdb is open in another program"));
    assert!(said(&app, &format!("(process {})", other.id())), "{:?}", painted(&app));
    assert_eq!(app.state().window_count(), 0);
    if let Some(out) = render_dir() {
        app.render().unwrap().save(out.join("duckdb-form-held.png")).unwrap();
    }
    // Closed there, it opens here, as it says.
    drop(other.stdin.take());
    other.wait().unwrap();
    app.get_by_label("Connect").click();
    wait_until(&mut app, "the workspace", |a| a.state().window_count() == 1 && listed(a, "plans"));
}

// ---- A window on one ---------------------------------------------------------------

#[test]
fn a_table_shows_what_it_holds() {
    let (_fx, db, mut app) = sales();
    let before = std::fs::read(&db).unwrap();
    for name in ["customers", "empty_one", "happy_customers", "plans"] {
        assert!(listed(&app, name), "{name}");
    }
    assert!(!listed(&app, "old_orders"), "another schema's");
    open(&mut app, "customers");
    for value in ["Grace Hopper", "2026-01-04", "happy", "[early, navy]", "{'city': London, 'country': GB}"] {
        assert!(said(&app, value), "{value}: {:?}", painted(&app).iter().map(|t| &t.0).collect::<Vec<_>>());
    }
    open(&mut app, "happy_customers");
    assert!(said(&app, "Grace Hopper"));
    to_structure(&mut app);
    assert!(said(&app, "CREATE VIEW happy_customers AS"));
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

#[test]
fn the_window_says_it_s_read_only_and_why() {
    let (_fx, _db, mut app) = sales();
    let mark = painted(&app).into_iter().find(|(t, ..)| t == "Read-only").expect("in the toolbar").2;
    app.event(Event::PointerMoved(mark.center()));
    wait_until(&mut app, "why", |a| said(a, SAYS));
}

/// Nothing can be staged, by key or by click, and what's asked for says why.
#[test]
fn nothing_offers_to_change_it() {
    let (_fx, db, mut app) = sales();
    let before = std::fs::read(&db).unwrap();
    open(&mut app, "plans");
    assert!(app.query_by_label("Insert").is_none());
    for command in [Command::SetNull, Command::DeleteRows, Command::DuplicateRow, Command::AddRow] {
        if let Some(key) = command.shortcut() {
            app.event(ottosql::menu::key_press(key));
            app.run_ok();
        }
    }
    app.event(Event::Paste("pasted".into()));
    app.run_ok();
    assert_eq!(staged(&app), 0);
    app.get_by_role_and_label(Role::Grid, "plans").focus();
    app.event(ottosql::menu::key_press(Command::AddRow.shortcut().unwrap()));
    app.run_ok();
    assert!(said(&app, SAYS), "the status bar says why");
    // The menu bar greys what changes something.
    let menus = app.state().workspace.as_ref().unwrap().menu_state(&app.ctx);
    for command in [Command::Import, Command::NewTable, Command::RenameTable, Command::TruncateTable] {
        assert!(!menus.is_lit(command), "{command:?}");
    }
    assert!(menus.is_lit(Command::Refresh) && menus.is_lit(Command::NewQuery));
    // Structure's too.
    to_structure(&mut app);
    let offers: Vec<_> = app
        .query_all_by_role(Role::Button)
        .filter_map(|b| b.accesskit_node().label())
        .filter(|l| ["Add ", "Drop ", "Edit ", "Change "].iter().any(|s| l.starts_with(s)))
        .collect();
    assert_eq!(offers, Vec::<String>::new());
    // And the table's own menu.
    app.get_by_role_and_label(Role::ListBoxOption, "plans").click_secondary();
    app.run_ok();
    for item in ["Import into…", "Rename…", "Truncate…", "Delete…"] {
        assert!(app.query_by_label(item).is_none(), "{item}");
    }
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

#[test]
fn a_query_tab_reads_and_refuses_a_change() {
    let (_fx, db, mut app) = sales();
    let before = std::fs::read(&db).unwrap();
    run(&mut app, "SELECT with_tax(100) || ' with tax' AS said", "120.0 with tax");
    run(&mut app, "DELETE FROM plans", "The file is open read-only, so nothing in it can be changed.");
    // DuckDB reads files by name alone: not from here.
    let elsewhere = db.with_file_name("elsewhere.csv");
    std::fs::write(&elsewhere, "secret\nfrom-another-file\n").unwrap();
    run(&mut app, &format!("SELECT * FROM '{}'", elsewhere.display()), "disabled by configuration");
    assert!(!said(&app, "from-another-file"));
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

/// A macro is a function here: read, and called in a query tab, but with no Edit.
/// DuckDB draws its plan in boxes, which only stand up in letters all one width, none cut.
#[test]
fn a_plan_s_boxes_line_up() {
    let (_fx, _db, mut app) = sales();
    run(&mut app, "EXPLAIN FROM customers c JOIN plans p ON p.name = c.plan", "QUERY PLAN");
    app.run_ok();
    let drawn: Vec<_> =
        painted(&app).into_iter().filter(|(t, ..)| t.starts_with(['╭', '│', '╰', '┌'])).collect();
    assert!(drawn.len() >= 3, "{drawn:?}");
    let letter =
        |(text, _, rect): &(String, egui::TextFormat, egui::Rect)| rect.width() / text.chars().count() as f32;
    let first = letter(&drawn[0]);
    for line in &drawn {
        assert!((letter(line) - first).abs() < 0.05, "{} by {first}: {line:?}", letter(line));
        assert!(!line.0.contains('…'), "{}", line.0);
    }
}

#[test]
fn a_macro_is_read_and_called() {
    let (_fx, _db, mut app) = sales();
    wait_until(&mut app, "the functions", |a| listed(a, "with_tax"));
    double_click(&mut app, Role::ListBoxOption, "with_tax");
    wait_until(&mut app, "its definition", |a| said(a, "MACRO with_tax(price) AS"));
    let offered = |app: &WorkspaceApp, what| app.query_by_role_and_label(Role::Button, what).is_some();
    assert!(offered(&app, "Call") && !offered(&app, "Edit"));
    app.get_by_role_and_label(Role::Button, "Call").click();
    wait_until(&mut app, "a call to it", |a| said(a, "SELECT with_tax("));
}

/// Its schemas are picked in the toolbar, as PostgreSQL's are, and queries follow.
#[test]
fn another_schema_is_picked_in_the_toolbar() {
    let (_fx, _db, mut app) = sales();
    wait_until(&mut app, "the schemas", |a| a.query_by_role_and_label(Role::ComboBox, "main").is_some());
    app.get_by_role_and_label(Role::ComboBox, "main").click();
    app.run_ok();
    app.get_by_label("archive").click();
    wait_until(&mut app, "its tables", |a| listed(a, "old_orders") && !listed(a, "plans"));
    run(
        &mut app,
        "SELECT 'the total is ' || total AS said FROM old_orders WHERE id = 1",
        "the total is 12.50",
    );
    open(&mut app, "old_orders");
    assert!(said(&app, "99.99"));
}

/// Two windows on one file share it, either can go first, and once both have, another
/// program can change it.
/// With nothing in `main`, the toolbar starts on another schema, and names are looked for in
/// that (until 27 Dec 2026 it said so and they weren't).
#[test]
fn with_nothing_in_main_names_are_looked_for_in_the_schema_shown() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("parts.duckdb");
    duckdb_file(
        &db,
        "CREATE SCHEMA billing; CREATE SCHEMA crm;
         CREATE TABLE billing.here AS SELECT 'in-billing' AS here;
         CREATE TABLE crm.here AS SELECT 'in-crm' AS here;",
    );
    let mut app = workspace_on_duck(&db);
    wait_until(&mut app, "the schemas", |a| a.query_by_role_and_label(Role::ComboBox, "billing").is_some());
    run(&mut app, "SELECT here FROM here", "in-billing");
}

#[test]
fn two_windows_on_one_file() {
    let (_fx, db, mut app) = app_with_sales();
    let ctx = app.ctx.clone();
    app.get_by_label("Connect").click();
    wait_until(&mut app, "a window", |a| a.state().window_count() == 1 && listed(a, "plans"));
    app.state_mut().menu_command(Command::NewWindow, egui::ViewportId::ROOT, &ctx);
    wait_until(&mut app, "two", |a| a.state().window_count() == 2);
    wait_until(&mut app, "its tables", |a| {
        a.query_all_by_role_and_label(Role::ListBoxOption, "plans").count() == 2
    });
    assert!(!others_can_change(&db));
    let second = *app.state().workspace_viewports().iter().find(|v| **v != egui::ViewportId::ROOT).unwrap();
    app.state_mut().menu_command(Command::CloseWindow, second, &ctx);
    wait_until(&mut app, "one", |a| a.state().window_count() == 1);
    double_click(&mut app, Role::ListBoxOption, "plans");
    wait_until(&mut app, "its rows", |a| said(a, "starter"));
    assert!(!others_can_change(&db), "the first still has it");
    app.state_mut().menu_command(Command::CloseWindow, egui::ViewportId::ROOT, &ctx);
    wait_until(&mut app, "none", |a| a.state().window_count() == 0);
    wait_until(&mut app, "the file let go", |_| others_can_change(&db));
}

/// Open when the app quit, it's open again at the next launch, its table too.
#[test]
fn it_reopens_at_the_next_launch() {
    let (fx, _db, app) = app_with_sales();
    drop(app);
    let mut app = fx.reopening();
    app.get_by_label("Connect").click();
    wait_until(&mut app, "a window", |a| a.state().window_count() == 1 && listed(a, "plans"));
    double_click(&mut app, Role::ListBoxOption, "customers");
    wait_until(&mut app, "its rows", |a| said(a, "Grace Hopper"));
    wait_until(&mut app, "saved", |_| fx.saved_windows().windows.iter().any(|w| !w.tabs.is_empty()));
    drop(app);
    let mut app = fx.reopening();
    wait_until(&mut app, "its rows again", |a| a.state().window_count() == 1 && said(a, "Grace Hopper"));
    assert!(said(&app, "Read-only"));
}

// ---- Changing it ------------------------------------------------------------------------

/// Puts the grid's cursor `down` rows and `right` columns in.
fn go(app: &mut WorkspaceApp, table: &str, down: usize, right: usize) {
    app.get_by_role_and_label(Role::Grid, table).focus();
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

/// Types over the cell the cursor's on.
fn typed(app: &mut WorkspaceApp, text: &str) {
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.key_press(Key::Backspace);
    if !text.is_empty() {
        app.event(Event::Text(text.into()));
    }
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();
}

fn press(app: &mut WorkspaceApp, command: Command) {
    app.event(ottosql::menu::key_press(command.shortcut().unwrap()));
    app.run_ok();
}

fn commit(app: &mut WorkspaceApp, says: &str) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::S);
    wait_until(app, says, |a| said(a, says));
}

/// Closes the window, and waits till the file's let go.
fn close(app: WorkspaceApp, db: &Path) {
    drop(app);
    let since = std::time::Instant::now();
    while !others_can_change(db) {
        assert!(since.elapsed().as_secs() < 10, "the file's still held");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(!db.with_file_name("sales.duckdb.wal").exists(), "something's left beside it");
}

/// What the file has once the window's gone: read by DuckDB alone, with nothing beside it.
fn left_in(app: WorkspaceApp, db: &Path, sql: &str) -> String {
    close(app, db);
    let sql = format!("SELECT CAST(({sql}) AS VARCHAR)");
    duckdb::Connection::open(db).unwrap().query_row(&sql, [], |r| r.get(0)).unwrap()
}

/// Cells typed over, one emptied, a row added, one copied and one deleted, over two tables,
/// in one commit.
#[test]
fn rows_are_changed_added_and_deleted() {
    let (_fx, db, mut app) = sales_to_change();
    open(&mut app, "customers");
    // Name, feels, tags and address of the first; the enum, list and struct as DuckDB reads them.
    for (right, text) in [
        (2, "Grace B. Hopper"),
        (5, "so-so"),
        (6, "[early, 'navy, retired']"),
        (7, "{'city': Arlington, 'country': US}"),
    ] {
        go(&mut app, "customers", 0, right);
        typed(&mut app, text);
    }
    go(&mut app, "customers", 1, 5);
    press(&mut app, Command::SetNull);
    go(&mut app, "customers", 2, 0);
    press(&mut app, Command::DeleteRows);
    assert_eq!(staged(&app), 6);
    open(&mut app, "plans");
    go(&mut app, "plans", 2, 0);
    press(&mut app, Command::DuplicateRow);
    // The key's box is open for the copy, whose price came with it.
    for (right, text) in [(0, "4"), (1, "team"), (3, "25")] {
        go(&mut app, "plans", 0, right);
        typed(&mut app, text);
    }
    assert_eq!(staged(&app), 7);
    commit(&mut app, "Committed 7 changes in 2 tables");
    assert_eq!(staged(&app), 0);
    wait_until(&mut app, "the new row, read back", |a| {
        said(a, "team") && a.state().stats().cache.loading == 0
    });
    let kept = left_in(
        app,
        &db,
        "SELECT (SELECT string_agg(concat_ws('|', id, name, feels, tags::VARCHAR, address), ' ' ORDER BY id) FROM customers)
             || ' / ' || (SELECT string_agg(concat_ws('|', id, name, monthly_price, seats), ' ' ORDER BY id) FROM plans)",
    );
    assert_eq!(
        kept,
        "1|Grace B. Hopper|so-so|[early, 'navy, retired']|{'city': Arlington, 'country': US} \
         2|Alan Turing|[]|{'city': London, 'country': GB} / \
         1|starter|49.00|3 2|growth|149.00|10 3|scale|499.00 4|team|499.00|25"
    );
}

/// What DuckDB won't take is said, nothing's written, and the edits stay to be put right.
#[test]
fn a_commit_that_fails_keeps_the_edits() {
    let (_fx, db, mut app) = sales_to_change();
    open(&mut app, "customers");
    go(&mut app, "customers", 0, 2);
    typed(&mut app, "Grace");
    go(&mut app, "customers", 1, 5);
    typed(&mut app, "furious");
    commit(&mut app, "Commit failed: Conversion Error");
    assert_eq!(staged(&app), 2);
    // Pointed at by a customer, its name can't change (DuckDB's own limit), which is said.
    go(&mut app, "customers", 1, 5);
    typed(&mut app, "cross");
    open(&mut app, "plans");
    go(&mut app, "plans", 0, 1);
    typed(&mut app, "basic");
    commit(&mut app, "Commit failed: Rows in another table point at this one");
    assert_eq!(staged(&app), 3);
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    commit(&mut app, "Committed 2 changes in 1 table");
    let kept = "SELECT string_agg(name || ' ' || feels, ', ' ORDER BY id) FROM customers WHERE id < 3";
    assert_eq!(left_in(app, &db, kept), "Grace happy, Alan Turing cross");
}

/// A query tab's transaction has the row: who has it is said, and once it's over the same
/// commit lands. A COMMIT of one that had failed isn't "Done".
#[test]
fn a_query_tab_and_the_grid_don_t_lose_each_other_s_changes() {
    let (_fx, db, mut app) = sales_to_change();
    run(&mut app, "BEGIN", "Done");
    run(&mut app, "UPDATE plans SET seats = 4 WHERE id = 1", "1 row affected");
    open(&mut app, "plans");
    go(&mut app, "plans", 0, 3);
    typed(&mut app, "5");
    commit(&mut app, "Commit failed: Another tab or window has changed the same rows");
    assert_eq!(staged(&app), 1);
    run(&mut app, "ROLLBACK", "Done");
    open(&mut app, "plans");
    commit(&mut app, "Committed 1 change in 1 table");

    run(&mut app, "BEGIN", "Done");
    run(&mut app, "DELETE FROM customers", "3 rows affected");
    run(&mut app, "SELECT nope FROM plans", "Referenced column \"nope\" not found");
    run(&mut app, "COMMIT", "Not committed: something before it in the transaction had failed");
    assert!(said(&app, "run it again from BEGIN"));
    run(&mut app, "SELECT count(*) || ' of them' FROM customers", "3 of them");
    run(&mut app, "INSERT INTO archive.old_orders VALUES (77, 1.5)", "1 row affected");
    let kept = "SELECT (SELECT seats FROM plans WHERE id = 1) || ' ' || (SELECT count(*) FROM customers)
        || ' ' || (SELECT total FROM archive.old_orders WHERE id = 77)";
    assert_eq!(left_in(app, &db, kept), "5 3 1.50");
}

/// Its rows can be changed and a file's brought in, not yet its tables changed: none of that
/// is offered, and what a key asks for says so.
#[test]
fn only_what_can_be_done_is_offered() {
    let (_fx, db) = sales_file();
    // Before and after the window has it: Windows lets nobody read it meanwhile.
    let before = std::fs::read(&db).unwrap();
    let mut app = window_on(&db, true, Theme::Light, 1.0, egui::vec2(1280.0, 800.0));
    open(&mut app, "plans");
    go(&mut app, "plans", 0, 3);
    assert!(app.query_by_label("Insert").is_some());
    let menus = app.state().workspace.as_ref().unwrap().menu_state(&app.ctx);
    for command in
        [Command::AddRow, Command::DuplicateRow, Command::DeleteRows, Command::SetNull, Command::Import]
    {
        assert!(menus.is_lit(command), "{command:?}");
    }
    for command in [Command::NewTable, Command::RenameTable, Command::TruncateTable, Command::DeleteTable] {
        assert!(menus.is_lit(command), "{command:?}");
    }
    app.get_by_role_and_label(Role::ListBoxOption, "plans").click_secondary();
    app.run_ok();
    for item in ["Export…", "Import into…", "Rename…", "Truncate…", "Delete…"] {
        assert!(app.query_by_label(item).is_some(), "{item}");
    }
    app.key_press(Key::Escape);
    app.run_ok();
    // Its keys and checks came with it, and stay: no way to add, change or drop one.
    to_structure(&mut app);
    let menus = app.state().workspace.as_ref().unwrap().menu_state(&app.ctx);
    assert!(menus.is_lit(Command::AddColumn) && menus.is_lit(Command::AddIndex));
    assert!(!menus.is_lit(Command::AddForeignKey) && !menus.is_lit(Command::AddCheck));
    let mut offers: Vec<_> = app
        .query_all_by_role(Role::Button)
        .filter_map(|b| b.accesskit_node().label())
        .filter(|l| ["Add ", "Drop ", "Edit ", "Change "].iter().any(|s| l.starts_with(s)))
        .collect();
    offers.sort();
    assert_eq!(offers, OFFERS);
    assert!(said(&app, "DuckDB takes checks only with a new table."));
    // An empty table's note has both ways to fill it.
    double_click(&mut app, Role::ListBoxOption, "empty_one");
    app.get_by_role_and_label(Role::RadioButton, "Data").click();
    wait_until(&mut app, "its note", |a| a.query_by_label("Insert Row").is_some());
    assert!(app.query_by_label("Import…").is_some());
    // Pressed before the structure's read, it says to try again in a moment.
    let since = std::time::Instant::now();
    while staged(&app) == 0 && since.elapsed().as_secs() < 10 {
        app.get_by_label("Insert Row").click();
        app.run_ok();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(staged(&app), 1);
    // A macro's definition opens in a query tab, which can change it.
    wait_until(&mut app, "the functions", |a| listed(a, "with_tax"));
    double_click(&mut app, Role::ListBoxOption, "with_tax");
    wait_until(&mut app, "its definition", |a| said(a, "MACRO with_tax(price) AS"));
    assert!(app.query_by_role_and_label(Role::Button, "Edit").is_some());
    close(app, &db);
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

/// Bytes, a column worked out by DuckDB, one of several types at once, and a table with no
/// key: each is changed as it can be, or says why not.
#[test]
fn a_cell_that_can_t_be_changed_says_why() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("sales.duckdb");
    duck_file(&db);
    let odd = "CREATE SEQUENCE odd_ids START 10;
        CREATE TABLE odd (id INTEGER PRIMARY KEY DEFAULT nextval('odd_ids'), raw BLOB,
            either UNION(n INTEGER, t VARCHAR), n INTEGER, twice INTEGER GENERATED ALWAYS AS (n * 2));
        INSERT INTO odd (id, raw, either, n) VALUES (1, '\\xDE\\xADok', 5, 4);
        CREATE TABLE no_key AS SELECT 'a row' AS words;";
    duckdb::Connection::open(&db).unwrap().execute_batch(odd).unwrap();
    let mut config = file_connection(Driver::Duckdb, "sales", &db);
    config.file.allow_changes = true;
    let mut app = workspace_with(config, None, Theme::Light, 1.0, egui::vec2(1280.0, 800.0));
    wait_until(&mut app, "the tables list", |a| listed(a, "odd"));
    open(&mut app, "odd");
    for (right, why) in [
        (2, "either holds values of more than one type, which only a SQL tab can change so far."),
        (4, "twice is computed by the database."),
    ] {
        go(&mut app, "odd", 0, right);
        app.key_press(Key::Enter);
        app.run_ok();
        assert!(said(&app, why), "{why}: {:?}", painted(&app).iter().map(|t| &t.0).collect::<Vec<_>>());
        app.event(Event::Paste("pasted".into()));
        app.run_ok();
        press(&mut app, Command::SetNull);
        assert_eq!(staged(&app), 0, "{why}");
    }
    go(&mut app, "odd", 0, 1);
    typed(&mut app, "é");
    assert!(said(
        &app,
        "raw holds bytes. Type them as hex, such as 0xAB, or as letters with \\xAB among them."
    ));
    app.key_press(Key::Escape);
    app.run_ok();
    go(&mut app, "odd", 0, 1);
    typed(&mut app, "0x00ff41");
    // The copy leaves out what it can't be sure of, and says so.
    press(&mut app, Command::DuplicateRow);
    assert!(said(&app, "Duplicated, but for the key, the unique columns and values of mixed types"));
    app.key_press(Key::Escape);
    app.run_ok();
    commit(&mut app, "Committed 2 changes in 1 table");
    open(&mut app, "no_key");
    go(&mut app, "no_key", 0, 0);
    app.key_press(Key::Enter);
    app.run_ok();
    assert!(said(&app, "This table has no primary key"));
    let kept = "SELECT string_agg(concat_ws(' ', id, hex(raw), union_tag(either), n, twice), ', ' ORDER BY id) FROM odd";
    assert_eq!(left_in(app, &db, kept), "1 00FF41 n 4 8, 10 DEAD6F6B 4 8");
}

/// Longer than any test would wait.
const ENDLESS: &str =
    "SELECT count(*) FROM range(1000000000) a, range(100000) b WHERE a.range % 7 = b.range % 5";

/// Quit in the middle of a query, in a transaction with changes: the query's stopped, not
/// waited for, and the file's as it was committed.
#[test]
fn quitting_in_the_middle_of_a_query_harms_nothing() {
    let (_fx, db, mut app) = sales_to_change();
    run(&mut app, "UPDATE plans SET seats = 4 WHERE id = 1", "1 row affected");
    run(&mut app, "BEGIN", "Done");
    run(&mut app, "DELETE FROM customers", "3 rows affected");
    run(&mut app, ENDLESS, "Running…");
    let kept = "SELECT (SELECT seats FROM plans WHERE id = 1) || ' ' || (SELECT count(*) FROM customers)";
    let started = std::time::Instant::now();
    assert_eq!(left_in(app, &db, kept), "4 3");
    assert!(started.elapsed().as_secs() < 10, "{:?}", started.elapsed());
}

/// On a file open for changes too, a filter can't make one, whoever wrote it.
#[test]
fn a_filter_changes_nothing_where_changes_can_be_made() {
    let (_fx, db, mut app) = sales_to_change();
    open(&mut app, "plans");
    app.get_by_role_and_label(Role::Button, "Where").click();
    app.run_ok();
    for (filter, why) in [
        (
            "(SELECT count(*) FROM query('DROP TABLE plans')) = 0",
            "It calls query, which isn't run from here.",
        ),
        ("id = 1; DELETE FROM plans", ";"),
        ("id IN (DELETE FROM plans RETURNING id)", "DELETE"),
    ] {
        set_text(&mut app, "WHERE", filter);
        app.key_press(Key::Enter);
        wait_until(&mut app, why, |a| said(a, why));
    }
    assert_eq!(left_in(app, &db, "SELECT count(*) FROM plans"), "3");
}

// ---- What goes out of it --------------------------------------------------------------

/// Picks Export… from a table's menu, and waits for what it'll write.
fn export(app: &mut WorkspaceApp, table: &str) {
    app.get_by_role_and_label(Role::ListBoxOption, table).click_secondary();
    app.run_ok();
    app.get_by_label("Export…").click();
    wait_until(app, "the dialog", |a| said(a, &format!("Export {table}")));
}

fn save_to(app: &mut WorkspaceApp, path: &Path) {
    app.state_mut().workspace.as_mut().unwrap().save_next_export_to(path.to_owned());
    app.get_by_role_and_label(Role::Button, "Save…").click();
    wait_until(app, "it to be written", |a| said(a, "Exported ") && path.exists());
}

/// A table exported as SQL makes the same table in a new file, by DuckDB itself.
#[test]
fn a_table_is_exported_and_loads_into_another_file() {
    let (fx, db, mut app) = sales();
    let before = std::fs::read(&db).unwrap();
    export(&mut app, "customers");
    wait_until(&mut app, "the preview", |a| said(a, "id,email,name,plan,signed_up,feels,tags,address"));
    let csv = fx.dir.path().join("customers.csv");
    save_to(&mut app, &csv);
    let text = std::fs::read_to_string(&csv).unwrap();
    assert!(
        text.contains("1,grace@mail.dev,Grace Hopper,scale,2026-01-04,happy,\"[early, navy]\","),
        "{text}"
    );
    assert!(text.ends_with("3,ada@engine.org,Ada Lovelace,starter,2026-03-09,,,\n"), "{text}");

    export(&mut app, "plans");
    app.get_by_role_and_label(Role::RadioButton, "SQL").click();
    app.run_ok();
    app.get_by_label("Start with CREATE TABLE").click();
    wait_until(&mut app, "the table's own SQL", |a| said(a, "CREATE TABLE \"plans\""));
    let sql = fx.dir.path().join("plans.sql");
    save_to(&mut app, &sql);
    let again = duckdb::Connection::open(fx.dir.path().join("again.duckdb")).unwrap();
    again.execute_batch(&std::fs::read_to_string(&sql).unwrap()).unwrap();
    let rows: String = again
        .query_row("SELECT string_agg(name || ' ' || monthly_price, ', ' ORDER BY id) FROM plans", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(rows, "starter 49.00, growth 149.00, scale 499.00");
    assert!(again.execute_batch("INSERT INTO plans VALUES (4, 'free', 0, 1)").is_err(), "its check came too");
    assert_eq!(std::fs::read(&db).unwrap(), before);
    let left: Vec<_> = std::fs::read_dir(fx.dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(!left.iter().any(|f| f.to_string_lossy().contains(".part")), "{left:?}");
}

#[test]
fn a_query_s_rows_are_all_exported() {
    let (fx, _db, mut app) = sales();
    run(&mut app, "FROM range(2500) t(n) SELECT n, 'row ' || n AS said, [n] AS list", "LIMIT 1,000 added");
    app.get_by_role_and_label(Role::Button, "Export…").click();
    wait_until(&mut app, "the dialog", |a| said(a, "Export the result"));
    app.get_by_label("All of them").click();
    app.run_ok();
    let csv = fx.dir.path().join("all.csv");
    save_to(&mut app, &csv);
    let text = std::fs::read_to_string(&csv).unwrap();
    assert_eq!(text.lines().count(), 2501);
    assert!(text.starts_with("n,said,list\n0,row 0,[0]\n") && text.ends_with("2499,row 2499,[2499]\n"));
}

/// A type holds every value of its enum: thousands of them would push what's beside it out
/// of reach, so it's said how many there are.
#[test]
fn an_enum_of_thousands_leaves_room_for_the_rest() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("sales.duckdb");
    duck_file(&db);
    let names = "CREATE TYPE names AS ENUM (SELECT 'name ' || n FROM range(20000) t(n));
        CREATE TABLE people AS SELECT n AS id, ('name ' || n)::names AS named FROM range(50) t(n);";
    duckdb::Connection::open(&db).unwrap().execute_batch(names).unwrap();
    let mut app = workspace_on_duck(&db);
    wait_until(&mut app, "the tables list", |a| listed(a, "people"));
    open(&mut app, "people");
    assert!(said(&app, "ENUM(20000 values)") && said(&app, "name 3"));
    to_structure(&mut app);
    let at = |text: &str| painted(&app).into_iter().find(|(t, ..)| t == text).map(|(.., rect)| rect);
    assert!(at("ENUM(20000 values)").is_some());
    assert!(at("Default").is_some_and(|rect| rect.right() < 1280.0), "{:?}", at("Default"));
}

// ---- Relations --------------------------------------------------------------------

#[test]
fn relations_show_what_points_where() {
    let (_fx, _db, mut app) = sales();
    let shown = |a: &WorkspaceApp| a.state().workspace.as_ref().unwrap().relations_shown();
    let names = |side: &[(String, Vec<String>)]| side.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    open(&mut app, "customers");
    app.get_by_role_and_label(Role::RadioButton, "Relations").click();
    wait_until(&mut app, "customers", |a| shown(a).is_some_and(|s| s.middle == "customers"));
    let of = shown(&app).unwrap();
    assert_eq!((names(&of.left), names(&of.right)), (vec![], vec!["plans".to_owned()]));
    // Another table opens on the view that's in front.
    double_click(&mut app, Role::ListBoxOption, "plans");
    wait_until(&mut app, "plans", |a| shown(a).is_some_and(|s| s.middle == "plans"));
    let of = shown(&app).unwrap();
    assert_eq!((names(&of.left), names(&of.right)), (vec!["customers".to_owned()], vec![]));
    // A view has none, as anywhere.
    open(&mut app, "happy_customers");
    assert!(app.query_by_role_and_label(Role::RadioButton, "Relations").is_none());
}

// ---- The AI ---------------------------------------------------------------------------

/// Nothing that's in a row, in anything sent.
fn no_row_was_sent(api: &FakeApi) {
    let everything = api.seen.lock().unwrap().join("\n");
    for value in ["Hopper", "mail.dev", "engine.org", "2026-02-11", "New York", "navy"] {
        assert!(!everything.contains(value), "{value} went to the AI");
    }
}

fn ask(app: &mut WorkspaceApp, words: &str) {
    app.get_by_label("Message the AI").focus();
    app.run_ok();
    app.event(Event::Text(words.into()));
    app.run_ok();
    app.key_press(Key::Enter);
    app.step();
}

/// A question goes with DuckDB's schema and the whole of its plan, and a change it answers
/// with is counted, and can't be made.
#[test]
fn the_ai_is_told_it_s_duckdb_and_counts_a_change() {
    let (_fx, db, mut app) = sales();
    let before = std::fs::read(&db).unwrap();
    let api = fake_api(vec![claude(
        "It drops them:\n```sql\nDELETE FROM customers WHERE feels = 'happy' OR list_contains(tags, 'navy');\n```\n\
         ```sql count\nSELECT count(*) FROM customers WHERE feels = 'happy' OR list_contains(tags, 'navy');\n```",
    )]);
    set_up(&mut app, &api);
    let sql = "SELECT p.name, count(*) FROM customers c JOIN plans p ON p.name = c.plan \
               JOIN plans q ON q.id = p.id JOIN customers d ON d.id = c.id GROUP BY ALL ORDER BY 2";
    run(&mut app, sql, "starter");
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.run_ok();
    ask(&mut app, "remove the happy ones");
    wait_until(&mut app, "its count", |a| said(a, "Changes 1 row"));
    let sent = body(&api, 0);
    let system = sent["system"][0]["text"].as_str().unwrap();
    for told in [
        "SQL for their DuckDB database",
        "DuckDB 2.",
        "feels ENUM('happy', 'so-so', 'cross')",
        "address STRUCT(city VARCHAR, country VARCHAR)",
        "archive.old_orders",
    ] {
        assert!(system.contains(told), "{told}: {system}");
    }
    let question = sent["messages"][0]["content"].to_string();
    assert!(question.contains("EXPLAIN for it"), "{question}");
    assert_eq!(question.matches("Seq Scan").count(), 4, "all of the plan: {question}");
    no_row_was_sent(&api);
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

/// The rows someone describes: the AI's filter goes in the bar, a value no row holds is
/// said with those there are, and it runs when it's asked to.
#[test]
fn describing_rows_writes_a_filter_duckdb_runs() {
    let (_fx, db, mut app) = sales();
    let before = std::fs::read(&db).unwrap();
    open(&mut app, "customers");
    app.get_by_role_and_label(Role::Button, "Where").click();
    app.run_ok();
    let api = fake_api(vec![claude(
        r#"{"where": "plan IN (SELECT name FROM plans WHERE name = 'Growth') AND len(tags) = 0", "order_by": "signed_up DESC"}"#,
    )]);
    set_up(&mut app, &api);
    app.run_ok();
    app.get_by_role_and_label(Role::TextInput, "Describe the rows you want").focus();
    app.run_ok();
    app.event(Event::Text("those on growth with no tags".into()));
    app.run_ok();
    app.key_press(Key::Enter);
    let warning = "No row in plans has name 'Growth', so this matches no rows.";
    wait_until(&mut app, "what's missing", |a| said(a, warning));
    let system = body(&api, 0)["system"][0]["text"].as_str().unwrap().to_owned();
    assert!(
        system.contains("on one DuckDB table") && system.contains("plan references plans (name)"),
        "{system}"
    );
    no_row_was_sent(&api);

    app.get_by_role_and_label(Role::Button, "growth").click();
    app.run_ok();
    app.key_press(Key::Enter);
    wait_until(&mut app, "its rows", |a| said(a, "1 of 3 rows match"));
    assert!(said(&app, "Alan Turing") && !said(&app, "Grace Hopper"));
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

/// What the AI wrote can't do more than read, whoever presses Return on it.
#[test]
fn a_filter_that_would_act_is_refused() {
    let (_fx, db, mut app) = sales();
    let before = std::fs::read(&db).unwrap();
    open(&mut app, "plans");
    app.get_by_role_and_label(Role::Button, "Where").click();
    app.run_ok();
    for (filter, why) in [
        ("write_log('x') IS NULL", "It calls write_log, which isn't run from here."),
        (
            "(SELECT count(*) FROM query('DROP TABLE plans')) = 0",
            "It calls query, which isn't run from here.",
        ),
        (
            "(SELECT count(*) FROM read_text('/etc/hosts')) = 1",
            "It calls read_text, which isn't run from here.",
        ),
        ("id = 1; DELETE FROM plans", ";"),
    ] {
        set_text(&mut app, "WHERE", filter);
        app.key_press(Key::Enter);
        wait_until(&mut app, why, |a| said(a, why));
    }
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

/// A mistake in a query is DuckDB's own words, which Fix with AI sends on.
#[test]
fn a_mistake_can_be_put_right_by_the_ai() {
    let (_fx, _db, mut app) = sales();
    let api = fake_api(vec![claude("It's `name`:\n```sql\nSELECT name FROM plans ORDER BY id;\n```")]);
    set_up(&mut app, &api);
    run(&mut app, "SELECT nmae FROM plans ORDER BY id;", "Referenced column \"nmae\" not found");
    app.get_by_role_and_label(Role::Button, "Fix with AI").click();
    wait_until(&mut app, "its answer", |a| a.query_by_label("Replace statement").is_some());
    let sent = body(&api, 0)["messages"][0]["content"].to_string();
    assert!(sent.contains("DuckDB refused it: Binder Error: Referenced column"), "{sent}");
    app.get_by_label("Replace statement").click();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    wait_until(&mut app, "its rows", |a| said(a, "starter") && said(a, "growth"));
    no_row_was_sent(&api);
}

// ---- Bringing a file in -----------------------------------------------------------------

/// Three new customers, one of them with a mood that isn't one and one with a plan that isn't,
/// and one that's there already.
const NEW_CUSTOMERS: &str = "id,email,name,plan,signed_up,feels,tags,address
4,noor@sun.io,Noor Haddad,growth,2026-10-01,happy,\"[new, 'a, b']\",\"{'city': Dubai, 'country': AE}\"
5,ines@lab.pt,Ines Costa,premium,2026-10-02,happy,[],
6,tom@shop.co,Tom Okafor,starter,2026-10-02,furious,,
1,grace@mail.dev,Grace B. Hopper,scale,2026-01-04,so-so,,
7,mei@mail.cn,Mei Lin,scale,,cross,,
";

fn import_rows(app: &mut WorkspaceApp, rows: &str) {
    app.get_by_role_and_label(Role::Button, &format!("Import {rows}")).click();
    app.run_ok();
}

/// Every row's checked by what DuckDB's columns take, then they go in, and one that's there is
/// updated.
#[test]
fn a_file_is_imported_into_a_table() {
    let (fx, db, mut app) = sales_to_change();
    let path = file(&fx, "october.csv", NEW_CUSTOMERS.as_bytes());
    import_into(&mut app, "customers", &path);
    wait_until(&mut app, "the preview", |a| said(a, "5 rows · 8 columns"));
    next(&mut app);
    checked(&mut app);
    for problem in [
        "1 row has 'premium', which plans doesn't",
        "row 4 furious",
        "1 is there already: row 5",
        // In the file, it can't be left to the column's default.
        "1 row is empty, which signed_up can't be: row 6",
    ] {
        assert!(said(&app, problem), "{problem}");
    }
    assert!(!button_enabled(&app, "Next"));
    app.get_by_role_and_label(Role::RadioButton, "Updates it").click();
    app.run_ok();
    checked(&mut app);
    app.get_by_label("Leave out the 3 rows with problems").click();
    app.run_ok();
    next(&mut app);
    wait_until(&mut app, "the last step", |a| said(a, "Import 2 rows into customers?"));
    assert!(said(&app, "ON CONFLICT (\"id\") DO UPDATE SET"));
    import_rows(&mut app, "2 rows");
    wait_until(&mut app, "it's in", |a| said(a, "Imported 2 rows into customers"));
    let kept = "SELECT string_agg(concat_ws('|', id, name, signed_up, feels, tags::VARCHAR, address), ' ' ORDER BY id)
        FROM customers WHERE id IN (1, 4) OR id > 4";
    assert_eq!(
        left_in(app, &db, kept),
        "1|Grace B. Hopper|2026-01-04|so-so 4|Noor Haddad|2026-10-01|happy|[new, 'a, b']|{'city': Dubai, 'country': AE}"
    );
}

/// The row DuckDB refuses is named and nothing's kept; so with one it can't update as others
/// point at it, which is said with what to do.
#[test]
fn a_row_duckdb_refuses_is_named_and_nothing_is_kept() {
    let (fx, db, mut app) = sales_to_change();
    let path = file(&fx, "plans.csv", b"id,name,monthly_price\n7,team,20\n8,free,0\n");
    import_into(&mut app, "plans", &path);
    wait_until(&mut app, "the preview", |a| said(a, "2 rows · 3 columns"));
    next(&mut app);
    checked(&mut app);
    next(&mut app);
    import_rows(&mut app, "2 rows");
    wait_until(&mut app, "it's refused", |a| said(a, "Row 3 was refused, so nothing was imported"));
    assert!(said(&app, "CHECK constraint failed"), "DuckDB's words");
    app.get_by_role_and_label(Role::Button, "Back to the columns").click();
    app.run_ok();
    app.key_press(Key::Escape);
    app.run_ok();

    let path = file(&fx, "seats.csv", b"id,name,monthly_price\n7,team,20\n2,growth,150\n");
    import_into(&mut app, "plans", &path);
    wait_until(&mut app, "the preview", |a| said(a, "2 rows · 3 columns"));
    next(&mut app);
    checked(&mut app);
    app.get_by_role_and_label(Role::RadioButton, "Updates it").click();
    app.run_ok();
    checked(&mut app);
    next(&mut app);
    import_rows(&mut app, "2 rows");
    wait_until(&mut app, "it's refused", |a| said(a, "Row 3 was refused, so nothing was imported"));
    assert!(said(&app, "Leave those columns out"));
    app.get_by_role_and_label(Role::Button, "Back to the columns").click();
    app.run_ok();
    app.get_by_role_and_label(Role::RadioButton, "Is skipped").click();
    app.run_ok();
    checked(&mut app);
    next(&mut app);
    import_rows(&mut app, "2 rows");
    wait_until(&mut app, "it's in", |a| said(a, "1 there already, skipped"));
    let kept = "SELECT string_agg(concat_ws(' ', id, name, monthly_price), ', ' ORDER BY id) FROM plans";
    assert_eq!(left_in(app, &db, kept), "1 starter 49.00, 2 growth 149.00, 3 scale 499.00, 7 team 20.00");
}

/// DuckDB numbers no column by itself: a new table's ids come from a sequence made with it,
/// which goes on with the next row.
#[test]
fn a_file_is_imported_into_a_new_table() {
    let (fx, db, mut app) = sales_to_change();
    let csv = "sku,price,added,active,big\nA-1,9.50,2026-10-01,true,18446744073709551616\nB-2,12,2026-10-02,false,1\nC-3,,,,\n";
    let path = file(&fx, "stock.csv", csv.as_bytes());
    app.state_mut().workspace.as_mut().unwrap().import_next_from(path);
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::I);
    app.run_ok();
    wait_until(&mut app, "the dialog", |a| {
        said(a, "Import into a new table") && said(a, "3 rows · 5 columns")
    });
    next(&mut app);
    checked(&mut app);
    for (column, type_name) in [
        ("sku", "VARCHAR"),
        ("price", "DECIMAL(4,2)"),
        ("added", "DATE"),
        ("active", "BOOLEAN"),
        ("big", "HUGEINT"),
    ] {
        let label = format!("{column} type");
        let combo = app.get_by_role_and_label(Role::ComboBox, &label);
        assert_eq!(combo.accesskit_node().value().as_deref(), Some(type_name), "{column}");
    }
    next(&mut app);
    wait_until(&mut app, "the last step", |a| said(a, "Import 3 rows into stock?"));
    assert!(said(&app, "CREATE SEQUENCE \"stock_id_seq\""), "what runs");
    import_rows(&mut app, "3 rows");
    wait_until(&mut app, "it's in", |a| said(a, "Imported 3 rows into stock") && listed(a, "stock"));
    // A row added in the grid has the next number.
    open(&mut app, "stock");
    press(&mut app, Command::AddRow);
    go(&mut app, "stock", 0, 1);
    typed(&mut app, "D-4");
    commit(&mut app, "Committed 1 change in 1 table");
    let kept =
        "SELECT string_agg(concat_ws(' ', id, sku, price, added, active, big), ', ' ORDER BY id) FROM stock";
    assert_eq!(
        left_in(app, &db, kept),
        "1 A-1 9.50 2026-10-01 true 18446744073709551616, 2 B-2 12.00 2026-10-02 false 1, 3 C-3, 4 D-4"
    );
}

/// Bytes as hex or DuckDB's own letters, and a column that holds more than one type, which text
/// can't say the type for.
#[test]
fn bytes_and_a_column_of_several_types_are_read_as_duckdb_would() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("sales.duckdb");
    duck_file(&db);
    let odd = "CREATE TABLE odd (raw BLOB PRIMARY KEY, numbers UNION(n INTEGER, d DATE));
        INSERT INTO odd VALUES ('\\xDE\\xADok', 5);";
    duckdb::Connection::open(&db).unwrap().execute_batch(odd).unwrap();
    let mut config = file_connection(Driver::Duckdb, "sales", &db);
    config.file.allow_changes = true;
    let mut app = workspace_with(config, None, Theme::Light, 1.0, egui::vec2(1280.0, 860.0));
    wait_until(&mut app, "the tables list", |a| listed(a, "odd"));
    let path = file(&fx, "odd.csv", b"raw,numbers\n0xDEAD6F6B,\n0x00FF,7\n0x006F6B,\n");
    import_into(&mut app, "odd", &path);
    wait_until(&mut app, "the preview", |a| said(a, "3 rows · 2 columns"));
    next(&mut app);
    checked(&mut app);
    assert!(said(&app, "can't say which of the column's types"), "7 could be the text");
    assert!(said(&app, "there already: row 2"), "the same bytes, written another way");
    app.get_by_role_and_label(Role::RadioButton, "Is skipped").click();
    app.run_ok();
    checked(&mut app);
    assert!(!button_enabled(&app, "Next"));
    app.get_by_label("Leave out the 1 row with problems").click();
    app.run_ok();
    next(&mut app);
    import_rows(&mut app, "2 rows");
    wait_until(&mut app, "it's in", |a| said(a, "1 there already, skipped"));
    let kept =
        "SELECT string_agg(concat_ws(' ', hex(raw), numbers, numbers IS NULL), ', ' ORDER BY raw) FROM odd";
    assert_eq!(left_in(app, &db, kept), "006F6B true, DEAD6F6B 5 false");
}

/// DuckDB has a row's manager in before the row, one INSERT after the other.
#[test]
fn a_row_can_point_at_another_row_of_the_file() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("sales.duckdb");
    duck_file(&db);
    let staff =
        "CREATE TABLE staff (id INTEGER PRIMARY KEY, name VARCHAR, manager_id INTEGER REFERENCES staff(id))";
    duckdb::Connection::open(&db).unwrap().execute_batch(staff).unwrap();
    let mut config = file_connection(Driver::Duckdb, "sales", &db);
    config.file.allow_changes = true;
    let mut app = workspace_with(config, None, Theme::Light, 1.0, egui::vec2(1280.0, 860.0));
    wait_until(&mut app, "the tables list", |a| listed(a, "staff"));
    let csv = b"id,name,manager_id\n1,Grace,\n2,Alan,1\n3,Ada,99\n4,Tom,3\n5,Mei,2\n";
    import_into(&mut app, "staff", &file(&fx, "staff.csv", csv));
    wait_until(&mut app, "the preview", |a| said(a, "5 rows · 3 columns"));
    next(&mut app);
    checked(&mut app);
    assert!(said(&app, "2 rows have values staff doesn't: '99',"));
    app.get_by_label("Leave out the 2 rows with problems").click();
    app.run_ok();
    next(&mut app);
    import_rows(&mut app, "3 rows");
    wait_until(&mut app, "it's in", |a| said(a, "Imported 3 rows into staff"));
    let kept = "SELECT string_agg(concat_ws(' ', id, name, manager_id), ', ' ORDER BY id) FROM staff";
    assert_eq!(left_in(app, &db, kept), "1 Grace, 2 Alan 1, 5 Mei 2");
}

/// Beside a query tab's open transaction, who's in the way is said, and it goes in after.
#[test]
fn an_import_beside_a_query_tab_s_transaction_waits_for_nobody() {
    let (fx, db, mut app) = sales_to_change();
    run(&mut app, "BEGIN", "Done");
    run(&mut app, "ALTER TABLE plans ADD COLUMN note VARCHAR", "Done");
    let path = file(&fx, "plans.csv", b"id,name,monthly_price\n7,team,20\n");
    import_into(&mut app, "plans", &path);
    wait_until(&mut app, "the preview", |a| said(a, "1 row · 3 columns"));
    next(&mut app);
    checked(&mut app);
    next(&mut app);
    import_rows(&mut app, "1 row");
    wait_until(&mut app, "it's refused", |a| said(a, "Another tab or window is changing the same table."));
    app.get_by_role_and_label(Role::Button, "Back to the columns").click();
    app.run_ok();
    app.key_press(Key::Escape);
    app.run_ok();
    run(&mut app, "COMMIT", "Done");
    import_into(&mut app, "plans", &path);
    wait_until(&mut app, "the preview", |a| said(a, "1 row · 3 columns"));
    next(&mut app);
    checked(&mut app);
    next(&mut app);
    import_rows(&mut app, "1 row");
    wait_until(&mut app, "it's in", |a| said(a, "Imported 1 row into plans"));
    let kept = "SELECT concat_ws(' ', name, monthly_price, seats, coalesce(note, 'no note')) FROM plans WHERE id = 7";
    assert_eq!(left_in(app, &db, kept), "team 20.00 no note");
}

// ---- As it looks -------------------------------------------------------------------

#[test]
fn render_duckdb() {
    let Some(out) = render_dir() else { return };
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let fx = Fixture::new();
        let (duck, lite) = (fx.dir.path().join("sales.duckdb"), fx.dir.path().join("shop.db"));
        duck_file(&duck);
        sqlite_file(&lite);
        fx.seed(&[
            server("app · postgres", Driver::Postgres, Environment::Local, "localhost", "app"),
            sqlite_connection("shop.sqlite", &lite),
            file_connection(Driver::Duckdb, "sales.duckdb", &duck),
        ]);
        let mut app = fx.harness_scaled(theme, 2.0);
        let save = |app: &mut App, what: &str| {
            app.render().unwrap().save(out.join(format!("duckdb-{what}-{name}.png"))).unwrap();
        };
        app.get_by_label("sales.duckdb").click();
        app.run_ok();
        app.get_by_label("Test connection").click();
        wait_until(&mut app, "it opens", |a| said(a, "Opened sales.duckdb"));
        save(&mut app, "form");
        app.get_by_role_and_label(Role::CheckBox, "Read-only").click();
        app.run_ok();
        save(&mut app, "form-changes");
        app.get_by_role_and_label(Role::CheckBox, "Read-only").click();
        app.run_ok();
        set_text(&mut app, "Database file", &lite.display().to_string());
        app.get_by_label("Test connection").click();
        wait_until(&mut app, "it doesn't", |a| said(a, "isn't a DuckDB file"));
        save(&mut app, "form-wrong");

        let (_fx, _db, mut app) = sales_in(false, theme, 2.0, egui::vec2(1280.0, 800.0));
        let save = |app: &mut WorkspaceApp, what: &str| {
            app.render().unwrap().save(out.join(format!("duckdb-{what}-{name}.png"))).unwrap();
        };
        open(&mut app, "customers");
        save(&mut app, "data");
        to_structure(&mut app);
        save(&mut app, "structure");
        run(&mut app, "DELETE FROM plans", "open read-only");
        save(&mut app, "query");
        run(
            &mut app,
            "EXPLAIN SELECT p.name, count(*) FROM customers c JOIN plans p ON p.name = c.plan GROUP BY ALL",
            "QUERY PLAN",
        );
        save(&mut app, "plan");
        double_click(&mut app, Role::ListBoxOption, "customers");
        app.run_ok();
        app.get_by_role_and_label(Role::RadioButton, "Relations").click();
        wait_until(&mut app, "Relations", |a| {
            a.state().workspace.as_ref().unwrap().relations_shown().is_some()
        });
        app.run_ok();
        save(&mut app, "relations");
        export(&mut app, "customers");
        app.get_by_role_and_label(Role::RadioButton, "SQL").click();
        app.run_ok();
        app.get_by_label("Start with CREATE TABLE").click();
        wait_until(&mut app, "the preview", |a| said(a, "CREATE TABLE customers"));
        save(&mut app, "export");

        // Open for changes, with a few staged.
        let (_fx, _db, mut app) = sales_in(true, theme, 2.0, egui::vec2(1280.0, 800.0));
        let save = |app: &mut WorkspaceApp, what: &str| {
            app.render().unwrap().save(out.join(format!("duckdb-{what}-{name}.png"))).unwrap();
        };
        open(&mut app, "customers");
        go(&mut app, "customers", 0, 5);
        typed(&mut app, "furious");
        go(&mut app, "customers", 2, 0);
        press(&mut app, Command::DeleteRows);
        save(&mut app, "editing");
        commit(&mut app, "Commit failed: Conversion Error");
        save(&mut app, "commit-failed");

        // A file brought in: into a table, with problems, and into a new one.
        let (fx, _db, mut app) = sales_in(true, theme, 2.0, egui::vec2(1280.0, 800.0));
        let save = |app: &mut WorkspaceApp, what: &str| {
            app.render().unwrap().save(out.join(format!("duckdb-{what}-{name}.png"))).unwrap();
        };
        let path = file(&fx, "october.csv", NEW_CUSTOMERS.as_bytes());
        import_into(&mut app, "customers", &path);
        wait_until(&mut app, "the preview", |a| said(a, "5 rows · 8 columns"));
        next(&mut app);
        checked(&mut app);
        save(&mut app, "import-columns");
        app.get_by_label("A new table").click();
        app.run_ok();
        checked(&mut app);
        next(&mut app);
        wait_until(&mut app, "the last step", |a| said(a, "into october?"));
        save(&mut app, "import-review");
    }
}
