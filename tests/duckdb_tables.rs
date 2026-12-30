//! Changing the tables of a DuckDB file in the app (CONN-17): made, altered, renamed, emptied
//! and deleted as another database's are, with what DuckDB won't do said before Commit, in
//! the places the others say theirs. What each change does to the file is beside the driver
//! (src/db/duckdb_driver/tests/altering.rs).
//!
//! Set `OTTOSQL_RENDER_DIR=/some/dir` as well to write PNGs.

mod common;

use std::path::{Path, PathBuf};

use common::*;
use egui::{Event, Key, Modifiers, Role, Theme};
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::menu::Command;
use ottosql::model::Driver;

const SHOP: &str = "
CREATE TABLE plans (id INTEGER PRIMARY KEY, name VARCHAR NOT NULL UNIQUE, seats INTEGER);
CREATE TABLE customers (
    id INTEGER PRIMARY KEY,
    name VARCHAR NOT NULL,
    plan VARCHAR REFERENCES plans (name),
    score VARCHAR DEFAULT 'none'
);
CREATE INDEX customers_name_idx ON customers (name);
CREATE TABLE notes (id INTEGER, body VARCHAR, stars VARCHAR);
CREATE TABLE people (id INTEGER PRIMARY KEY, boss INTEGER REFERENCES people (id));
CREATE VIEW starred AS SELECT id, stars FROM notes;
CREATE SCHEMA other;
CREATE TABLE other.elsewhere (id INTEGER PRIMARY KEY);
INSERT INTO plans VALUES (1, 'starter', 3), (2, 'growth', 10);
INSERT INTO customers VALUES (1, 'Grace', 'growth', '4'), (2, 'Alan', 'starter', '5'), (3, 'Ada', NULL, NULL);
INSERT INTO notes VALUES (1, 'first', '3'), (2, 'second', '5'), (3, 'third', 'five');
INSERT INTO people VALUES (1, NULL);
INSERT INTO people VALUES (2, 1);
";

fn shop() -> (Fixture, PathBuf, WorkspaceApp) {
    shop_in(Theme::Light, 1.0)
}

fn shop_in(theme: Theme, scale: f32) -> (Fixture, PathBuf, WorkspaceApp) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("shop.duckdb");
    duckdb_file(&db, SHOP);
    let mut config = file_connection(Driver::Duckdb, "shop", &db);
    config.file.allow_changes = true;
    let mut app = workspace_with(config, None, theme, scale, egui::vec2(1280.0, 800.0));
    wait_until(&mut app, "the tables list", |a| listed(a, "plans"));
    (fx, db, app)
}

fn listed(app: &WorkspaceApp, table: &str) -> bool {
    app.query_by_role_and_label(Role::ListBoxOption, table).is_some()
}

fn said(app: &WorkspaceApp, text: &str) -> bool {
    painted(app).iter().any(|(t, ..)| t.contains(text))
}

fn staged(app: &WorkspaceApp) -> usize {
    app.state().workspace.as_ref().unwrap().staged_edits()
}

fn enabled(app: &WorkspaceApp, label: &str) -> bool {
    !app.get_by_role_and_label(Role::Button, label).accesskit_node().is_disabled()
}

fn click(app: &mut WorkspaceApp, role: Role, label: &str) {
    app.get_by_role_and_label(role, label).click();
    app.run_ok();
}

fn structure_of(app: &mut WorkspaceApp, table: &str) {
    double_click(app, Role::ListBoxOption, table);
    app.run_ok();
    if app.query_by_role_and_label(Role::Code, "DDL").is_none() {
        app.get_by_role_and_label(Role::RadioButton, "Structure").click();
    }
    wait_until(app, "the DDL and the rows", |a| {
        a.query_by_role_and_label(Role::Code, "DDL").is_some()
            && a.query_by_role_and_label(Role::Button, "Add a column").is_some()
    });
}

/// Types into the cell editor that has focus, replacing what's there.
fn type_over(app: &mut WorkspaceApp, text: &str, then: Key) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text(text.into()));
    app.key_press(then);
    app.run_ok();
}

/// A column's name typed over, then its type where there's one to type.
fn change(app: &mut WorkspaceApp, column: &str, name: &str, type_name: Option<&str>) {
    app.get_by_role_and_label(Role::Row, column).focus();
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();
    match type_name {
        None => type_over(app, name, Key::Enter),
        Some(type_name) => {
            type_over(app, name, Key::Tab);
            type_over(app, type_name, Key::Enter);
        }
    }
}

fn add_column(app: &mut WorkspaceApp, name: &str, type_name: &str) {
    click(app, Role::Button, "Add a column");
    type_over(app, name, Key::Tab);
    type_over(app, type_name, Key::Enter);
}

/// Picks an option in the list a combo box opened.
fn pick(app: &mut WorkspaceApp, option: &str) {
    for click in [false, true] {
        let node = app
            .query_all_by_label(option)
            .find(|n| n.accesskit_node().role() == Role::Button)
            .unwrap_or_else(|| panic!("no option {option}"));
        if click {
            node.click()
        } else {
            node.scroll_to_me()
        }
        app.run_ok();
    }
}

fn undo(app: &mut WorkspaceApp) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
}

/// Commit, once the rows have been looked at.
fn commit(app: &mut WorkspaceApp) {
    wait_until(app, "the rows' checks", |a| a.query_by_label_contains("checking the rows").is_none());
    app.key_press_modifiers(Modifiers::COMMAND, Key::S);
    // Not by the notice, which may be an earlier one's.
    wait_until(app, "it's committed", |a| {
        let shown = || painted(a).iter().map(|(t, ..)| t.clone()).collect::<Vec<_>>();
        assert!(!said(a, "Commit failed"), "{:?}", shown());
        staged(a) == 0
    });
}

/// Commit pressed where it can't go, which opens the preview that says why.
fn refused(app: &mut WorkspaceApp, why: &str) {
    wait_until(app, "the rows' checks", |a| a.query_by_label_contains("checking the rows").is_none());
    app.key_press_modifiers(Modifiers::COMMAND, Key::S);
    app.run_ok();
    assert!(said(app, "A schema change can't commit as it is"));
    let shown: String = painted(app).iter().map(|(t, ..)| t.replace('\n', " ") + "\n").collect();
    assert!(shown.contains(why), "{why} isn't in\n{shown}");
    // Out of the way of the rows again.
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
    app.run_ok();
    assert!(!said(app, why));
}

/// Right-clicks a table, picks what to do and waits for what the dialog reads.
fn dialog(app: &mut WorkspaceApp, table: &str, item: &str) {
    app.get_by_role_and_label(Role::ListBoxOption, table).click_secondary();
    app.run_ok();
    app.get_by_label(item).click();
    app.run_ok();
    wait_until(app, "the dialog's facts", |a| a.query_by_label("WILL RUN").is_some());
}

fn shows(app: &WorkspaceApp, text: &str) -> bool {
    app.query_by_label_contains(text).is_some()
}

fn cancel(app: &mut WorkspaceApp) {
    click(app, Role::Button, "Cancel");
}

/// What the file has once the window's gone.
fn left_in(app: WorkspaceApp, db: &Path, sql: &str) -> String {
    drop(app);
    let since = std::time::Instant::now();
    loop {
        let found = duckdb::Connection::open(db).and_then(|conn| {
            conn.query_row(&format!("SELECT CAST(({sql}) AS VARCHAR)"), [], |r| r.get::<_, Option<String>>(0))
        });
        match found {
            Ok(found) => return found.unwrap_or_default(),
            Err(e) if since.elapsed().as_secs() > 10 => panic!("{e}"),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
        }
    }
}

const TABLES: &str = "SELECT string_agg(table_name, ' ' ORDER BY table_name) FROM duckdb_tables()";

fn columns_of(table: &str) -> String {
    format!(
        "SELECT string_agg(column_name || ' ' || data_type || CASE WHEN is_nullable THEN '' ELSE '!' END, ', ' \
         ORDER BY column_index) FROM duckdb_columns() WHERE table_name = '{table}'"
    )
}

// ---- Columns and indexes ----------------------------------------------------------------

/// Renamed, retyped, added and dropped by typing in Structure, in one commit.
#[test]
fn a_table_s_columns_change_as_they_re_typed() {
    let (_fx, db, mut app) = shop();
    structure_of(&mut app, "notes");
    // A value that isn't a number stops the new type, and is shown.
    change(&mut app, "stars", "stars", Some("INTEGER"));
    refused(&mut app, "Could not convert string 'five'");
    undo(&mut app);
    assert_eq!(staged(&app), 0);

    change(&mut app, "body", "text", None);
    change(&mut app, "id", "id", Some("BIGINT"));
    add_column(&mut app, "seen", "BOOLEAN");
    click(&mut app, Role::Button, "Drop stars");
    // The view reads stars: it's said, and DuckDB drops it all the same.
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
    app.run_ok();
    let shown: Vec<_> = painted(&app).iter().map(|(t, ..)| t.clone()).collect();
    assert!(said(&app, "DuckDB drops it anyway"), "{shown:?}");
    commit(&mut app);
    assert_eq!(left_in(app, &db, &columns_of("notes")), "id BIGINT, text VARCHAR, seen BOOLEAN");
}

/// A new column by the name of one that's dropped, and one by the name of one that's renamed.
#[test]
fn a_new_column_takes_a_name_that_s_let_go_of() {
    let (_fx, db, mut app) = shop();
    structure_of(&mut app, "notes");
    click(&mut app, Role::Button, "Drop stars");
    add_column(&mut app, "stars", "INTEGER");
    change(&mut app, "body", "text", None);
    add_column(&mut app, "body", "BOOLEAN");
    assert_eq!(staged(&app), 4);
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
    app.run_ok();
    let shown: String = painted(&app).iter().map(|(t, ..)| t.replace('\n', " ") + "\n").collect();
    let view = "view starred uses stars by name, so it will use the column that takes the name.";
    assert!(shown.contains(view), "{shown}");
    commit(&mut app);
    let left = left_in(app, &db, &columns_of("notes"));
    assert_eq!(left, "id INTEGER, text VARCHAR, stars INTEGER, body BOOLEAN");
    let rows = "SELECT string_agg(concat_ws(' ', id, text, stars, body), ', ' ORDER BY id) FROM notes";
    let conn = duckdb::Connection::open(&db).unwrap();
    let rows: String = conn.query_row(rows, [], |r| r.get(0)).unwrap();
    assert_eq!(rows, "1 first, 2 second, 3 third", "nothing of the old columns' in the new ones");
}

/// An index on a table has to go, in a commit of its own, before its columns change.
#[test]
fn an_index_goes_before_its_table_s_columns_change() {
    let (_fx, db, mut app) = shop();
    structure_of(&mut app, "customers");
    change(&mut app, "score", "points", None);
    refused(&mut app, "DuckDB won't rename a column while the table has the index customers_name_idx.");
    click(&mut app, Role::Button, "Drop customers_name_idx");
    refused(
        &mut app,
        "DuckDB can't safely drop the index customers_name_idx and rename a column in one commit.",
    );
    // The rename taken back, the index goes; then the rename.
    undo(&mut app);
    undo(&mut app);
    click(&mut app, Role::Button, "Drop customers_name_idx");
    commit(&mut app);
    wait_until(&mut app, "it's read again", |a| {
        a.query_by_label_contains("customers_name_idx").is_none()
            && a.query_by_role_and_label(Role::Row, "score").is_some()
    });
    change(&mut app, "score", "points", None);
    commit(&mut app);
    // One built again, with no order to pick and no method: DuckDB has the one of each.
    wait_until(&mut app, "the new name", |a| a.query_by_role_and_label(Role::Row, "points").is_some());
    click(&mut app, Role::Button, "Add an index");
    click(&mut app, Role::ComboBox, "Column 1");
    pick(&mut app, "points");
    assert!(!said(&app, "ascending") && app.query_by_label("Method").is_none());
    assert!(!said(&app, "Add a condition"));
    click(&mut app, Role::Button, "Add index");
    commit(&mut app);
    let sql = "SELECT string_agg(sql, ' ') FROM duckdb_indexes()";
    assert_eq!(left_in(app, &db, sql), "CREATE INDEX customers_points_idx ON customers(points);");
}

/// Columns in a key, or before one, stay; so does a table's shape while another points at it.
#[test]
fn what_a_key_is_on_stays_as_it_is() {
    let (_fx, db, mut app) = shop();
    structure_of(&mut app, "plans");
    change(&mut app, "seats", "places", None);
    refused(&mut app, "in a table another one points at, and customers has a foreign key to it.");
    undo(&mut app);
    // What it takes all the same.
    add_column(&mut app, "about", "VARCHAR");
    commit(&mut app);
    structure_of(&mut app, "customers");
    click(&mut app, Role::Button, "Drop plan");
    refused(&mut app, "plan is in a foreign key, which DuckDB can't drop, so it has to stay.");
    // Nothing offers to change its keys, and it says when they can be made.
    assert!(app.query_by_role_and_label(Role::Button, "Add a foreign key").is_none());
    assert!(app.query_by_role_and_label(Role::Button, "Add a check").is_none());
    assert!(said(&app, "DuckDB takes foreign keys only with a new table."));
    assert_eq!(
        left_in(app, &db, &columns_of("plans")),
        "id INTEGER!, name VARCHAR!, seats INTEGER, about VARCHAR"
    );
}

// ---- A new table ------------------------------------------------------------------------

/// Its id numbers itself, from a sequence made with it; a key and a check come with it, and
/// aren't asked for the names and rules DuckDB doesn't keep.
#[test]
fn a_new_table_comes_with_its_keys_and_a_sequence() {
    let (_fx, db, mut app) = shop();
    let ctx = app.ctx.clone();
    app.state_mut().workspace.as_mut().unwrap().menu_command(Command::NewTable, &ctx);
    app.run_ok();
    app.event(Event::Text("bills".into()));
    app.run_ok();
    assert!(said(&app, "sequence"), "what numbers its id");
    add_column(&mut app, "plan", "INTEGER");
    add_column(&mut app, "price", "DECIMAL(10,2)");

    click(&mut app, Role::Button, "Add a foreign key");
    assert!(app.query_by_label("Key name").is_none() && app.query_by_label("On delete").is_none());
    app.get_by_label("Table it points at").click();
    app.run_ok();
    assert!(app.query_by_role_and_label(Role::Button, "other.elsewhere").is_none(), "not out of its schema");
    pick(&mut app, "plans");
    wait_until(&mut app, "plans' structure", |a| !said(a, "reading…"));
    click(&mut app, Role::ComboBox, "Column 1");
    pick(&mut app, "price");
    assert!(said(&app, "DuckDB wants a foreign key's columns to have the same type on both sides"));
    assert!(!enabled(&app, "Add key"));
    app.get_by_label("Column 1").click();
    app.run_ok();
    pick(&mut app, "plan");
    click(&mut app, Role::Button, "Add key");

    click(&mut app, Role::Button, "Add a check");
    assert!(app.query_by_label("Check name").is_none());
    app.get_by_label("Expression").focus();
    app.run_ok();
    app.event(Event::Text("price > 0".into()));
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();

    let ddl = app.get_by_role_and_label(Role::Code, "DDL").accesskit_node().value().unwrap_or_default();
    for line in [
        "CREATE SEQUENCE IF NOT EXISTS main.bills_id_seq;",
        "DEFAULT nextval('main.bills_id_seq') PRIMARY KEY",
        "    FOREIGN KEY (plan) REFERENCES main.plans (id)",
        "    CHECK (price > 0)",
    ] {
        assert!(ddl.contains(line), "{line} isn't in\n{ddl}");
    }
    commit(&mut app);
    wait_until(&mut app, "the table in the list", |a| listed(a, "bills"));

    // Two rows by the grid, without an id.
    wait_until(&mut app, "its empty grid", |a| {
        a.query_by_role(Role::Grid).is_some() && a.query_by_label("Insert Row").is_some()
    });
    wait_for_structure(&mut app);
    app.get_by_role(Role::Grid).focus();
    app.run_ok();
    for _ in 0..2 {
        app.event(ottosql::menu::key_press(Command::AddRow.shortcut().unwrap()));
        app.run_ok();
        // Out of its first cell, which opens to be typed in.
        app.key_press(Key::Escape);
        app.run_ok();
    }
    assert_eq!(staged(&app), 2);
    commit(&mut app);

    // It goes, and its sequence with it when that's ticked.
    dialog(&mut app, "bills", "Delete…");
    assert!(shows(&app, "Delete the sequence bills_id_seq too"));
    assert!(!said(&app, "DROP SEQUENCE"));
    cancel(&mut app);
    let ids = "SELECT string_agg(id, ',') || ' ' || (SELECT count(*) FROM duckdb_sequences()) FROM bills";
    assert_eq!(left_in(app, &db, ids), "1,2 1");
}

// ---- Whole tables -----------------------------------------------------------------------

/// Each dialog says what DuckDB won't do and why, and its button waits.
#[test]
fn a_table_that_can_t_be_renamed_emptied_or_deleted_says_why() {
    let (_fx, db, mut app) = shop();
    for (table, item, why, button) in [
        (
            "customers",
            "Rename…",
            "customers has a foreign key to plans. DuckDB would rename it, but",
            "Stage rename",
        ),
        ("plans", "Rename…", "customers has a key pointing at it, and DuckDB won't rename", "Stage rename"),
        (
            "plans",
            "Truncate…",
            "2 rows of customers point at plans, so DuckDB won't truncate it.",
            "Stage truncate",
        ),
        ("people", "Truncate…", "1 row of its own point at others in it", "Stage truncate"),
        (
            "plans",
            "Delete…",
            "customers has a key pointing at it. DuckDB won't drop a table a key",
            "Stage delete",
        ),
    ] {
        dialog(&mut app, table, item);
        if item == "Rename…" {
            app.event(Event::Text("another".into()));
            app.run_ok();
        }
        assert!(shows(&app, why), "{table} {item}");
        assert!(!enabled(&app, button), "{table} {item}");
        for option in ["Drop ", "Truncate customers"] {
            assert!(
                app.query_all_by_role(Role::CheckBox)
                    .all(|b| { !b.accesskit_node().label().unwrap_or_default().starts_with(option) })
            );
        }
        cancel(&mut app);
    }
    assert_eq!(staged(&app), 0);
    assert_eq!(left_in(app, &db, TABLES), "customers elsewhere notes people plans");
}

/// Renamed, emptied and deleted where it can be; one that another points at goes after it, in
/// the same commit.
#[test]
fn tables_are_renamed_emptied_and_deleted() {
    let (_fx, db, mut app) = shop();
    dialog(&mut app, "notes", "Rename…");
    assert!(shows(&app, "The view starred uses notes by name"));
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("remarks".into()));
    app.run_ok();
    click(&mut app, Role::Button, "Stage rename");
    commit(&mut app);
    wait_until(&mut app, "its new name", |a| listed(a, "remarks") && !listed(a, "notes"));

    dialog(&mut app, "remarks", "Truncate…");
    click(&mut app, Role::Button, "Stage truncate");
    dialog(&mut app, "customers", "Delete…");
    click(&mut app, Role::Button, "Stage delete");
    dialog(&mut app, "plans", "Delete…");
    assert!(!shows(&app, "has a key pointing at it"), "it's going too");
    click(&mut app, Role::Button, "Stage delete");
    assert_eq!(staged(&app), 3);
    commit(&mut app);
    wait_until(&mut app, "them gone", |a| !listed(a, "customers") && !listed(a, "plans"));
    let left = format!("({TABLES}) || ' ' || (SELECT count(*) FROM remarks)");
    assert_eq!(left_in(app, &db, &format!("SELECT {left}")), "elsewhere people remarks 0");
}

/// A table with no rows pointing at it is emptied, though a key points at it.
#[test]
fn a_table_only_empty_ones_point_at_is_emptied() {
    let (_fx, db, mut app) = shop();
    dialog(&mut app, "customers", "Truncate…");
    click(&mut app, Role::Button, "Stage truncate");
    // Not yet: DuckDB counts them until it's committed.
    dialog(&mut app, "plans", "Truncate…");
    assert!(shows(&app, "2 rows of customers point at plans"));
    cancel(&mut app);
    commit(&mut app);
    dialog(&mut app, "plans", "Truncate…");
    assert!(!shows(&app, "point at plans"));
    click(&mut app, Role::Button, "Stage truncate");
    commit(&mut app);
    let rows = "(SELECT count(*) FROM plans) || ' ' || (SELECT count(*) FROM customers)";
    assert_eq!(left_in(app, &db, &format!("SELECT {rows}")), "0 0");
}

// ---- As it looks -------------------------------------------------------------------------

#[test]
fn render_duckdb_tables() {
    let Some(out) = render_dir() else { return };
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let (_fx, _db, mut app) = shop_in(theme, 2.0);
        let save = |app: &mut WorkspaceApp, what: &str| {
            app.render().unwrap().save(out.join(format!("duckdb-tables-{what}-{name}.png"))).unwrap();
        };
        structure_of(&mut app, "customers");
        save(&mut app, "structure");
        change(&mut app, "score", "points", None);
        refused(&mut app, "DuckDB won't rename a column while");
        save(&mut app, "held");
        undo(&mut app);
        for (table, item, what) in [
            ("customers", "Rename…", "rename"),
            ("plans", "Truncate…", "truncate"),
            ("plans", "Delete…", "delete"),
        ] {
            dialog(&mut app, table, item);
            save(&mut app, what);
            cancel(&mut app);
        }
        let ctx = app.ctx.clone();
        app.state_mut().workspace.as_mut().unwrap().menu_command(Command::NewTable, &ctx);
        app.run_ok();
        app.event(Event::Text("bills".into()));
        app.run_ok();
        add_column(&mut app, "plan", "INTEGER");
        click(&mut app, Role::Button, "Add a foreign key");
        app.get_by_label("Table it points at").click();
        app.run_ok();
        pick(&mut app, "plans");
        wait_until(&mut app, "plans' structure", |a| !said(a, "reading…"));
        save(&mut app, "new");
        cancel(&mut app);
        commit(&mut app);
        wait_until(&mut app, "the table in the list", |a| listed(a, "bills"));
        dialog(&mut app, "bills", "Delete…");
        save(&mut app, "delete-sequence");
        cancel(&mut app);
    }
}
