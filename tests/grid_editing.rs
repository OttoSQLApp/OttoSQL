//! Editing in the grid beyond a cell's value (CHG-9, proposal 11): NULL,
//! adding, duplicating and deleting rows, undo and redo, the larger editor,
//! and counting the rows that point at a row about to be deleted. Over the
//! SQLite shop, whose file is read back after each commit.

mod common;

use std::path::PathBuf;

use common::*;
use egui::os::OperatingSystem;
use egui::{Event, Key, Modifiers, Role, Theme};
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::model::Environment;

fn shop() -> (Fixture, PathBuf, WorkspaceApp) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("shop.sqlite3");
    shop_file(&db);
    let mut app = workspace_sized(&db, Theme::Light, Environment::Local, 1.0, egui::vec2(1280.0, 800.0));
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "plans").is_some()
    });
    (fx, db, app)
}

/// Opens a table, waits for its rows and its structure, and gives its grid focus.
fn open(app: &mut WorkspaceApp, table: &str) {
    double_click(app, Role::ListBoxOption, table);
    wait_until(app, "the grid", |a| {
        let s = a.state().stats();
        a.query_by_role_and_label(Role::Grid, table).is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
    wait_for_structure(app);
    app.get_by_role_and_label(Role::Grid, table).focus();
    app.run_ok();
}

/// Moves the cursor `down` rows and `right` columns from the top-left.
fn go(app: &mut WorkspaceApp, down: usize, right: usize) {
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

/// Types into the open cell editor and stages it.
fn type_in(app: &mut WorkspaceApp, text: &str) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text(text.into()));
    app.key_press(Key::Enter);
    app.run_ok();
}

fn staged(app: &WorkspaceApp) -> usize {
    app.state().workspace.as_ref().unwrap().staged_edits()
}

fn preview(app: &mut WorkspaceApp) {
    if app.query_by_label("Hide SQL").is_none() {
        app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
        app.run_ok();
    }
}

fn commit(app: &mut WorkspaceApp) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::S);
    wait_for(app, "Committed");
}

#[test]
fn alt_backspace_sets_null_where_the_column_allows_it() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 0, 4); // Grace's country
    app.key_press_modifiers(Modifiers::ALT, Key::Backspace);
    app.run_ok();
    assert_eq!(staged(&app), 1);
    go(&mut app, 0, 1); // email can't be NULL
    app.key_press_modifiers(Modifiers::ALT, Key::Backspace);
    app.run_ok();
    assert_eq!(staged(&app), 1);
    assert!(app.query_by_label_contains("email can't be NULL").is_some());
    preview(&mut app);
    assert!(
        app.query_by_label_contains("UPDATE \"customers\" SET \"country\" = NULL WHERE \"id\" = 1;")
            .is_some()
    );
    commit(&mut app);
    assert_eq!(sqlite_column(&db, "SELECT country FROM customers WHERE id = 1"), [None]);
}

/// The cell editor keeps to its column, no wider (B, design/cell-editor-width.html,
/// 2026-11-14; at least 180 points before, over the columns after it). It has a
/// NULL button where the column has room for one beside the text; a narrow one
/// does without, and ⌥⌫ sets NULL there all the same.
#[test]
fn the_cell_editor_keeps_to_its_column_with_a_null_button_where_there_s_room() {
    let (_fx, db, mut app) = shop();
    // A long note for Grace makes the notes column wide.
    sqlite_run(
        &db,
        "UPDATE customers SET notes = 'Prefers email; renewal call booked for the spring' WHERE id = 1",
    );
    open(&mut app, "customers");
    go(&mut app, 1, 8); // Alan's notes, NULL
    app.key_press(Key::Enter);
    app.run_ok();
    app.get_by_role_and_label(Role::Button, "Set to NULL").click();
    app.run_ok();
    // Alan's notes were NULL already: setting NULL again changes nothing.
    assert_eq!(staged(&app), 0);
    go(&mut app, 0, 8);
    app.key_press(Key::Enter);
    app.run_ok();
    app.get_by_role_and_label(Role::Button, "Set to NULL").click();
    app.run_ok();
    assert_eq!(staged(&app), 1);

    // Country is narrow: its editor stays inside it, without the button.
    go(&mut app, 0, 4);
    app.key_press(Key::Enter);
    app.run_ok();
    // Between the columns either side of it (a header's box sits a little inside its column).
    let editor = app.get_by_label("country, row 1").rect();
    let before = app.get_by_role_and_label(Role::ColumnHeader, "plan").rect();
    let after = app.get_by_role_and_label(Role::ColumnHeader, "signed_up").rect();
    assert!(editor.left() >= before.right() && editor.right() <= after.left(), "{editor:?}");
    assert!(app.query_by_role_and_label(Role::Button, "Set to NULL").is_none());
    app.key_press(Key::Escape);
    app.run_ok();
    app.key_press_modifiers(Modifiers::ALT, Key::Backspace);
    app.run_ok();
    assert_eq!(staged(&app), 2);
}

/// As editing starts the text stays where the cell had it, in the tall rows of
/// Roomy too, rather than jump up a few points (2026-11-14).
#[test]
fn the_cell_editor_s_text_sits_where_the_cell_s_did() {
    let (_fx, _db, mut app) = shop();
    let table =
        ottosql::settings::TableText { density: ottosql::settings::Density::Roomy, ..Default::default() };
    ottosql::fonts::apply(&app.ctx.clone(), &Default::default(), &table, &Default::default());
    app.run_ok();
    assert_eq!(ottosql::fonts::look(&app.ctx).row_height, 34.0);
    open(&mut app, "customers");
    go(&mut app, 0, 1);
    let drawn = |app: &WorkspaceApp| -> Vec<egui::Rect> {
        painted(app).into_iter().filter(|(t, ..)| t == "grace@mail.dev").map(|(_, _, r)| r).collect()
    };
    let cell = drawn(&app)[0];
    app.key_press(Key::Enter);
    app.run_ok();
    // The cell's own text is under the editor; the editor's comes after it.
    let editing = *drawn(&app).last().unwrap();
    assert!((editing.top() - cell.top()).abs() < 0.6, "{editing:?} {cell:?}");
    assert!((editing.left() - cell.left()).abs() < 1.0, "{editing:?} {cell:?}");
}

/// A new row's "required" is cut to its column, as a value is, rather than
/// run into the next one (2026-11-14).
#[test]
fn a_new_row_s_required_stays_in_its_column() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("tiny.sqlite3");
    sql_on_file(
        &db,
        "CREATE TABLE tiny (id INTEGER PRIMARY KEY, a TEXT NOT NULL, b TEXT NOT NULL); INSERT INTO tiny (a, b) VALUES ('x', 'y');",
    );
    let mut app = workspace_sized(&db, Theme::Light, Environment::Local, 1.0, egui::vec2(1280.0, 800.0));
    // Without column types, b's header is its one letter: about the narrowest
    // column; in 16-point text, "required" is wider than the room in it.
    let table = ottosql::settings::TableText { column_types: false, size: 16.0, ..Default::default() };
    ottosql::fonts::apply(&app.ctx.clone(), &Default::default(), &table, &Default::default());
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "tiny").is_some()
    });
    open(&mut app, "tiny");
    app.key_press_modifiers(Modifiers::COMMAND, Key::I);
    app.run_ok();
    // The editor opens on a; b's "required" shows in its narrow column.
    let column = app.get_by_role_and_label(Role::ColumnHeader, "b").rect();
    let required: Vec<egui::Rect> =
        painted(&app).into_iter().filter(|(t, ..)| t == "required").map(|(_, _, r)| r).collect();
    assert!(!required.is_empty());
    // Inside the cell's 10 points of padding; a header's box sits 4 points inside its column.
    for r in required {
        assert!(r.right() <= column.right() + 4.0 - 10.0 + 0.5, "{r:?} past {column:?}");
    }
}

/// Discarding a new row while its editor is open closes the editor too: it
/// isn't left over the row that takes the new one's place, where typing
/// would change that row (seen in the app 2026-11-14; here the editor closes
/// as Discard is pressed, so this guards the end, not that route).
#[test]
fn discarding_a_new_row_closes_its_editor() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    app.key_press_modifiers(Modifiers::COMMAND, Key::I);
    app.run_ok();
    assert!(app.query_by_label("email, row 1").is_some(), "the editor opens on the new row");
    // Discard pressed as a screen reader presses it, which leaves the editor its
    // focus, then its dialog's Discard the same way.
    app.get_by_role_and_label(Role::Button, "Discard").click_accesskit();
    app.run_ok();
    assert!(app.query_by_label_contains("Discard 1").is_some(), "it asks first");
    app.get_all_by_label("Discard").last().unwrap().click_accesskit();
    app.run_ok();
    assert_eq!(staged(&app), 0);
    assert!(app.query_by_label("email, row 1").is_none(), "no editor left on Grace's email");
    assert!(painted(&app).iter().any(|(t, ..)| t == "grace@mail.dev"));
}

#[test]
fn a_new_row_waits_for_its_required_columns_then_commits() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "customers");
    app.key_press_modifiers(Modifiers::COMMAND, Key::I);
    app.run_ok();
    // The editor opens on email, the first column it needs.
    assert!(app.query_by_label("email, row 1").is_some());
    type_in(&mut app, "katherine@nasa.gov");
    assert!(app.query_by_label_contains("a new row needs filling in").is_some());
    assert!(app.get_by_role_and_label(Role::Button, "Commit").accesskit_node().is_disabled());
    preview(&mut app);
    assert!(app.query_by_label("This new row needs name, plan before Commit.").is_some());

    go(&mut app, 0, 2);
    app.key_press(Key::Enter);
    app.run_ok();
    type_in(&mut app, "Katherine Johnson");
    go(&mut app, 0, 3);
    app.key_press(Key::Enter);
    app.run_ok();
    type_in(&mut app, "growth");
    assert!(app.query_by_label_contains("a new row needs filling in").is_none());
    assert!(
        app.query_by_label_contains(
            "INSERT INTO \"customers\" (\"email\", \"name\", \"plan\") VALUES ('katherine@nasa.gov', 'Katherine Johnson', 'growth');"
        )
        .is_some()
    );
    commit(&mut app);
    // The database filled the key, the date and mrr.
    assert_eq!(
        sqlite_column(
            &db,
            "SELECT id || ' ' || mrr || ' ' || (signed_up = date('now')) FROM customers WHERE email = 'katherine@nasa.gov'"
        ),
        [Some("3 0 1".to_owned())]
    );
}

#[test]
fn duplicating_copies_all_but_the_key_and_unique_columns() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 0, 2); // Grace
    app.key_press_modifiers(Modifiers::COMMAND, Key::D);
    app.run_ok();
    assert!(app.query_by_label_contains("Duplicated, but for the key and the unique columns").is_some());
    type_in(&mut app, "grace.h@mail.dev");
    preview(&mut app);
    assert!(
        app.query_by_label_contains(
            "INSERT INTO \"customers\" (\"email\", \"name\", \"plan\", \"country\", \"signed_up\", \"mrr\", \"tags\", \"notes\") \
             VALUES ('grace.h@mail.dev', 'Grace Hopper', 'scale', 'US',"
        )
        .is_some()
    );
}

#[test]
fn deleted_rows_are_struck_until_commit_removes_them() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 1, 0); // Alan
    app.key_press_modifiers(Modifiers::COMMAND, Key::Backspace);
    app.run_ok();
    assert_eq!(staged(&app), 1);
    // A deleted row can't be edited until the delete is taken back.
    app.key_press(Key::Enter);
    app.run_ok();
    assert!(app.query_by_label_contains("This row is deleted").is_some());
    preview(&mut app);
    assert!(app.query_by_label("DELETE FROM \"customers\" WHERE \"id\" = 2;").is_some());
    commit(&mut app);
    assert_eq!(sqlite_column(&db, "SELECT CAST(count(*) AS TEXT) FROM customers"), [Some("1".to_owned())]);
}

#[test]
fn the_menu_on_a_deleted_row_offers_revert_not_delete() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 0, 0); // Grace
    app.key_press_modifiers(Modifiers::COMMAND, Key::Backspace);
    app.run_ok();
    let grid = app.get_by_role_and_label(Role::Grid, "customers").rect();
    let at = grid.left_top() + egui::vec2(grid.width() / 2.0, 35.0);
    app.event(Event::PointerMoved(at));
    for pressed in [true, false] {
        let button = egui::PointerButton::Secondary;
        app.event(Event::PointerButton { pos: at, button, pressed, modifiers: Modifiers::NONE });
    }
    app.run_ok();
    let enabled = |app: &WorkspaceApp, label: &str| {
        !app.get_by_role_and_label(Role::Button, label).accesskit_node().is_disabled()
    };
    assert!(enabled(&app, "Revert"));
    assert!(!enabled(&app, "Delete row"));
    assert!(!enabled(&app, "Edit"));
}

#[test]
fn deleting_a_plan_says_the_database_will_refuse_while_customers_point_at_it() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "plans");
    go(&mut app, 2, 1); // scale, which Grace is on
    app.key_press_modifiers(Modifiers::COMMAND, Key::Backspace);
    app.run_ok();
    preview(&mut app);
    wait_for(&mut app, "so the database will refuse this delete");
    assert!(
        app.query_by_label_contains(
            "1 row in customers points at this row (customers.plan, ON DELETE NO ACTION)"
        )
        .is_some()
    );
    // The starter plan has no customers: nothing to say.
    go(&mut app, 0, 1);
    app.key_press_modifiers(Modifiers::COMMAND, Key::Backspace);
    app.run_ok();
    for _ in 0..20 {
        app.step();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    app.run_ok();
    assert_eq!(app.query_all_by_label_contains("points at this row").count(), 1);
}

/// On a slow server a row can be deleted before the table's structure is in, which says what
/// points at it. Nothing was said of it then, nor after (until 2026-12-26).
#[test]
fn a_row_deleted_before_the_structure_is_in_is_warned_of_all_the_same() {
    let (_fx, db, mut app) = shop();
    sqlite_run(
        &db,
        "CREATE TABLE seats (id INTEGER PRIMARY KEY, plan TEXT REFERENCES plans (name) ON DELETE CASCADE);
         INSERT INTO seats (plan) VALUES ('scale'), ('scale'), ('growth')",
    );
    open(&mut app, "plans");
    app.state_mut().workspace.as_mut().unwrap().structure_on_its_way();
    let delete = |app: &mut WorkspaceApp, row: usize| {
        go(app, row, 1);
        app.key_press_modifiers(Modifiers::COMMAND, Key::Backspace);
        app.run_ok();
    };
    let refused = "1 row in customers points at this row (customers.plan, ON DELETE NO ACTION), \
                   so the database will refuse this delete";
    let gone_too = "2 rows in seats point at this row (seats.plan, ON DELETE CASCADE), \
                    so the database will delete them too";
    delete(&mut app, 2); // scale
    assert_eq!(staged(&app), 1);
    preview(&mut app);
    wait_for(&mut app, refused);
    wait_for(&mut app, gone_too);
    // Taken back and deleted again, each is said once.
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    assert_eq!((staged(&app), app.query_all_by_label_contains("at this row").count()), (0, 0));
    delete(&mut app, 2);
    wait_for(&mut app, refused);
    wait_for(&mut app, gone_too);
    assert_eq!(app.query_all_by_label_contains("at this row").count(), 2);
    // Several at once, the table's tab closed before it's known.
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    go(&mut app, 0, 1);
    for _ in 0..2 {
        app.key_press_modifiers(Modifiers::SHIFT, Key::ArrowDown);
    }
    app.key_press_modifiers(Modifiers::COMMAND, Key::Backspace);
    app.key_press_modifiers(Modifiers::COMMAND, Key::W);
    app.run_ok();
    assert_eq!(staged(&app), 3);
    wait_for(&mut app, refused);
    wait_for(&mut app, gone_too);
    wait_for(&mut app, "1 row in seats points at this row (seats.plan, ON DELETE CASCADE)");
    assert_eq!(app.query_all_by_label_contains("Checking what points").count(), 0);
}

/// Right-clicks the rightmost cell that drew `text` on the row that drew `row`.
fn right_click(app: &mut WorkspaceApp, row: &str, text: &str) {
    let cells = painted(app);
    let on = cells.iter().find(|(t, ..)| t == row).unwrap_or_else(|| panic!("no {row}")).2.center().y;
    let at = cells
        .iter()
        .filter(|(t, _, r)| t == text && (r.center().y - on).abs() < 6.0)
        .max_by(|a, b| a.2.left().total_cmp(&b.2.left()))
        .unwrap_or_else(|| panic!("no {text} on {row}"))
        .2
        .center();
    app.event(Event::PointerMoved(at));
    app.run_ok();
    for pressed in [true, false] {
        let button = egui::PointerButton::Secondary;
        app.event(Event::PointerButton { pos: at, button, pressed, modifiers: Modifiers::NONE });
    }
    app.run_ok();
}

fn item_enabled(app: &WorkspaceApp, label: &str) -> bool {
    !app.get_by_role_and_label(Role::Button, label).accesskit_node().is_disabled()
}

#[test]
fn leaving_a_null_cell_s_editor_as_it_was_keeps_it_null() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 1, 8); // Alan's notes, NULL

    // Return, with nothing typed.
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(staged(&app), 0);

    // Clicking away.
    app.key_press(Key::Enter);
    app.run_ok();
    app.get_by_role_and_label(Role::Tab, "customers").click();
    app.run_ok();
    assert_eq!(staged(&app), 0);

    // Typing, then taking it back out.
    go(&mut app, 1, 8);
    app.key_press(Key::Enter);
    app.run_ok();
    app.event(Event::Text("x".into()));
    app.run_ok();
    app.key_press(Key::Backspace);
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(staged(&app), 0);
    assert_eq!(sqlite_column(&db, "SELECT notes FROM customers WHERE id = 2"), [None]);
}

#[test]
fn the_larger_editor_left_as_it_was_keeps_a_null() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 1, 8);
    app.key_press_modifiers(Modifiers::ALT, Key::Enter);
    wait_until(&mut app, "the larger editor", |a| {
        a.query_by_role_and_label(Role::Button, "Set to NULL").is_some()
    });
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    app.run_ok();
    assert_eq!(staged(&app), 0);
    assert!(app.query_by_role_and_label(Role::Button, "Set to NULL").is_none(), "it closed");
}

#[test]
fn a_new_row_s_cell_left_as_it_was_stays_out_of_the_insert() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    app.key_press_modifiers(Modifiers::COMMAND, Key::I);
    app.run_ok();
    app.key_press(Key::Escape); // email's editor, opened by itself
    app.run_ok();
    go(&mut app, 0, 8); // the new row's notes
    app.key_press(Key::Enter);
    app.run_ok();
    assert!(app.query_by_label("notes, row 1").is_some());
    app.key_press(Key::Enter);
    app.run_ok();
    let sql = insert(&mut app);
    assert!(!sql.contains("notes"), "{sql}");
}

/// The INSERT the preview has.
fn insert(app: &mut WorkspaceApp) -> String {
    preview(app);
    let insert = app.query_by_label_contains("INSERT INTO").expect("the INSERT");
    insert.accesskit_node().value().expect("its text")
}

/// Opens the cell the cursor's on and takes out what's in it.
fn clear(app: &mut WorkspaceApp) {
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.key_press(Key::Backspace);
    app.key_press(Key::Enter);
    app.run_ok();
}

/// A copied value goes as a typed one does, and undo brings it back; empty text that was asked
/// for stays, however often its cell is opened (2026-12-26).
#[test]
fn a_copied_row_s_cell_cleared_is_left_to_the_database() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 0, 2); // Grace
    app.key_press_modifiers(Modifiers::COMMAND, Key::D);
    app.run_ok();
    type_in(&mut app, "grace.h@mail.dev");
    let all = insert(&mut app);
    assert!(all.contains("\"country\"") && all.contains("\"mrr\""), "{all}");
    for column in [4, 6] {
        go(&mut app, 0, column); // her country, then mrr, 0 by default
        clear(&mut app);
    }
    let left = insert(&mut app);
    assert!(!left.contains("\"country\"") && !left.contains("\"mrr\""), "{left}");
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    let back = insert(&mut app);
    assert!(!back.contains("\"country\"") && back.contains("\"mrr\""), "{back}");
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    app.run_ok();
    assert_eq!(insert(&mut app), left);

    let y = painted(&app).iter().find(|(t, ..)| t == "grace.h@mail.dev").unwrap().2.center().y;
    let country = painted(&app)
        .into_iter()
        .filter(|(t, _, r)| t == "NULL" && (r.center().y - y).abs() < 6.0)
        .min_by(|a, b| a.2.left().total_cmp(&b.2.left()))
        .unwrap()
        .2
        .center();
    app.event(Event::PointerMoved(country));
    app.run_ok();
    for pressed in [true, false] {
        let button = egui::PointerButton::Secondary;
        app.event(Event::PointerButton { pos: country, button, pressed, modifiers: Modifiers::NONE });
    }
    app.run_ok();
    app.get_by_role_and_label(Role::Button, "Set to empty").click();
    app.run_ok();
    go(&mut app, 0, 4);
    clear(&mut app);
    assert!(insert(&mut app).contains("\"country\""));
    commit(&mut app);
    let new = "SELECT quote(country) || ' ' || mrr FROM customers WHERE email = 'grace.h@mail.dev'";
    assert_eq!(sqlite_column(&db, new), [Some("'' 0".to_owned())]);
}

/// The larger editor does the same.
#[test]
fn a_new_row_s_value_cleared_in_the_larger_editor_is_left_to_the_database() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    app.key_press_modifiers(Modifiers::COMMAND, Key::I);
    app.run_ok();
    app.key_press(Key::Escape); // email's editor, opened by itself
    app.run_ok();
    go(&mut app, 0, 8);
    app.key_press(Key::Enter);
    app.run_ok();
    type_in(&mut app, "a note");
    assert!(insert(&mut app).contains("\"notes\""));
    go(&mut app, 0, 8);
    app.key_press_modifiers(Modifiers::ALT, Key::Enter);
    wait_until(&mut app, "the larger editor", |a| {
        a.query_by_role_and_label(Role::MultilineTextInput, "notes").is_some()
    });
    app.get_by_role_and_label(Role::MultilineTextInput, "notes").focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.key_press(Key::Backspace);
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    app.run_ok();
    assert!(app.query_by_role_and_label(Role::MultilineTextInput, "notes").is_none(), "it closed");
    assert!(app.query_by_label_contains("Cleared notes").is_some());
    let left = insert(&mut app);
    assert!(!left.contains("\"notes\""), "{left}");
}

#[test]
fn clearing_a_cell_that_has_text_still_makes_it_empty() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 1, 4); // Alan's country, GB
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.key_press(Key::Backspace);
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(staged(&app), 1);
    commit(&mut app);
    assert_eq!(sqlite_column(&db, "SELECT country FROM customers WHERE id = 2"), [Some(String::new())]);
}

#[test]
fn set_to_empty_makes_a_null_text_cell_an_empty_string() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "customers");
    right_click(&mut app, "alan@corp.io", "NULL"); // his notes
    assert!(item_enabled(&app, "Set to empty"));
    app.get_by_role_and_label(Role::Button, "Set to empty").click();
    app.run_ok();
    assert_eq!(staged(&app), 1);
    preview(&mut app);
    assert!(
        app.query_by_label_contains("UPDATE \"customers\" SET \"notes\" = \'\' WHERE \"id\" = 2;").is_some()
    );
    commit(&mut app);
    assert_eq!(sqlite_column(&db, "SELECT notes FROM customers WHERE id = 2"), [Some(String::new())]);
}

#[test]
fn set_to_empty_is_only_for_text_columns() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    let drawn = painted(&app);
    let y = drawn.iter().find(|(t, ..)| t == "alan@corp.io").unwrap().2.center().y;
    let on_row: Vec<String> =
        drawn.iter().filter(|(_, _, r)| (r.center().y - y).abs() < 6.0).map(|(t, ..)| t.clone()).collect();
    // The id, a number; and the sign-up date.
    let date = on_row.iter().find(|t| t.len() == 10 && t.starts_with("20")).unwrap().clone();
    for cell in ["2".to_owned(), date] {
        right_click(&mut app, "alan@corp.io", &cell);
        assert!(!item_enabled(&app, "Set to empty"), "{cell}");
        app.key_press(Key::Escape);
        app.run_ok();
    }
    // A text one, to show the item isn't simply off.
    right_click(&mut app, "alan@corp.io", "Alan Turing");
    assert!(item_enabled(&app, "Set to empty"));
}

#[test]
fn the_right_click_menu_does_what_the_keys_do() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 1, 1);
    let grid = app.get_by_role_and_label(Role::Grid, "customers");
    grid.click_button_modifiers(egui::PointerButton::Secondary, Modifiers::NONE);
    app.run_ok();
    for item in [
        "Edit",
        "Open in editor",
        "Set to NULL",
        "Set to empty",
        "Revert",
        "Insert row",
        "Duplicate row",
        "Delete row",
        "Copy",
    ] {
        assert!(app.query_by_role_and_label(Role::Button, item).is_some(), "{item}");
    }
    app.get_by_role_and_label(Role::Button, "Insert row").click();
    app.run_ok();
    assert_eq!(staged(&app), 1);
    assert!(app.query_by_role_and_label(Role::Button, "Insert row").is_none(), "the menu closed");
}

/// On a Mac its keys are written as macOS menus write them: ↩ for Return and
/// ⌫ for the key marked delete, after the modifiers (XP-2; "⌥Enter" and
/// "⌘Backspace" before).
#[test]
fn the_right_click_menu_writes_a_mac_s_keys_on_a_mac() {
    let (_fx, _db, mut app) = shop();
    app.ctx.set_os(OperatingSystem::Mac);
    open(&mut app, "customers");
    right_click(&mut app, "grace@mail.dev", "Grace Hopper");
    let drawn: Vec<String> = painted(&app).into_iter().map(|(text, ..)| text).collect();
    for keys in ["↩", "⌥↩", "⌥⌫", "⌘⌫", "⌘D", "⌘I"] {
        assert!(drawn.iter().any(|t| t == keys), "{keys} in {drawn:?}");
    }
    for word in ["Enter", "Backspace", "Alt", "Ctrl"] {
        assert!(!drawn.iter().any(|t| t.contains(word)), "{word} in {drawn:?}");
    }
}

#[test]
fn enter_edits_the_cursors_cell_wherever_the_pointer_is() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    // The pointer rests over Grace's row while the keys move the cursor to Alan's email.
    let grid = app.get_by_role_and_label(Role::Grid, "customers").rect();
    app.event(Event::PointerMoved(grid.left_top() + egui::vec2(grid.width() / 2.0, 35.0)));
    app.run_ok();
    go(&mut app, 1, 1);
    app.key_press(Key::Enter);
    app.run_ok();
    assert!(app.query_by_label("email, row 2").is_some());
}

#[test]
fn undo_and_redo_step_through_changes_across_tables() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 0, 2);
    app.key_press(Key::Enter);
    app.run_ok();
    type_in(&mut app, "Grace B. Hopper");
    open(&mut app, "plans");
    go(&mut app, 0, 0);
    app.key_press_modifiers(Modifiers::COMMAND, Key::Backspace);
    app.run_ok();
    assert_eq!(staged(&app), 2);

    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    assert_eq!(staged(&app), 1);
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    assert_eq!(staged(&app), 0);
    // Undoing the edit brought customers forward.
    assert_eq!(app.state().workspace.as_ref().unwrap().active_tab(), Some("customers"));
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    app.run_ok();
    assert_eq!(staged(&app), 1);
}

#[test]
fn the_preview_drops_one_change_at_a_time() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 0, 4);
    app.key_press_modifiers(Modifiers::ALT, Key::Backspace);
    go(&mut app, 1, 0);
    app.key_press_modifiers(Modifiers::COMMAND, Key::Backspace);
    app.run_ok();
    preview(&mut app);
    assert_eq!(app.query_all_by_label("Drop this change").count(), 2);
    app.query_all_by_label("Drop this change").next().unwrap().click();
    app.run_ok();
    assert_eq!(staged(&app), 1);
    assert!(app.query_by_label("DELETE FROM \"customers\" WHERE \"id\" = 2;").is_some());
}

#[test]
fn a_long_value_opens_whole_in_the_larger_editor() {
    let (_fx, db, _) = shop();
    let note = "Called about annual billing. ".repeat(80);
    sqlite_run(&db, &format!("UPDATE customers SET notes = '{note}' WHERE id = 1"));
    let mut app = workspace_sized(&db, Theme::Light, Environment::Local, 1.0, egui::vec2(1280.0, 800.0));
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "plans").is_some()
    });
    open(&mut app, "customers");
    go(&mut app, 0, 8);
    app.key_press(Key::Enter);
    wait_for(&mut app, &format!("{} characters", ottosql::grid::thousands(note.len() as u64)));
    let editor = || app.get_by_role_and_label(Role::MultilineTextInput, "notes");
    let text = editor().accesskit_node().value().unwrap_or_default();
    assert_eq!(text.len(), note.len(), "read whole, not cut at 1,000");
    app.get_by_role_and_label(Role::MultilineTextInput, "notes").focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::End);
    app.event(Event::Text("Signed.".into()));
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    app.run_ok();
    assert_eq!(staged(&app), 1);
    commit(&mut app);
    let saved = sqlite_column(&db, "SELECT notes FROM customers WHERE id = 1")[0].clone().unwrap();
    assert_eq!(saved, format!("{note}Signed."));
}

/// Told it wasn't valid, the editor took no more typing, and what was in it could only be
/// thrown away (until 2026-12-24).
#[test]
fn format_on_json_that_isn_t_valid_says_so_and_lets_it_be_put_right() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "customers");
    let tags = app
        .query_all_by_role(Role::ColumnHeader)
        .position(|n| n.accesskit_node().label().is_some_and(|l| l.starts_with("tags")))
        .expect("a tags column");
    go(&mut app, 0, tags);
    app.key_press_modifiers(Modifiers::ALT, Key::Enter);
    app.run_ok();
    let text = |a: &WorkspaceApp| {
        a.get_by_role_and_label(Role::MultilineTextInput, "tags").accesskit_node().value().unwrap_or_default()
    };
    let format = |a: &mut WorkspaceApp| {
        a.get_by_role_and_label(Role::Button, "Format").click();
        a.run_ok();
    };
    let wrong = "That isn't valid JSON.";
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("{\"a\": 1".into()));
    app.run_ok();
    let box_ = app.get_by_role_and_label(Role::MultilineTextInput, "tags").rect();
    // As often as it's asked.
    for _ in 0..2 {
        format(&mut app);
        assert!(app.query_by_label(wrong).is_some());
        assert_eq!(text(&app), "{\"a\": 1", "left as it was typed");
        assert_eq!(app.get_by_role_and_label(Role::MultilineTextInput, "tags").rect(), box_, "nothing moves");
        assert!(item_enabled(&app, "Format"));
    }
    // It has the keys still, where they were.
    app.event(Event::Text("}".into()));
    app.run_ok();
    assert_eq!(text(&app), "{\"a\": 1}");
    assert!(app.query_by_label(wrong).is_none(), "till it's changed");
    format(&mut app);
    assert_eq!(text(&app), "{\n  \"a\": 1\n}");
    assert!(app.query_by_label(wrong).is_none());
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    app.run_ok();
    assert_eq!(staged(&app), 1);
    commit(&mut app);
    assert_eq!(
        sqlite_column(&db, "SELECT tags FROM customers WHERE id = 1"),
        [Some("{\n  \"a\": 1\n}".to_owned())]
    );
}

/// The database has the last word on it, as it does on a cell's: staging isn't held up.
#[test]
fn json_that_isn_t_valid_can_still_be_staged() {
    let (_fx, _db, mut app) = shop();
    open(&mut app, "customers");
    let tags = app
        .query_all_by_role(Role::ColumnHeader)
        .position(|n| n.accesskit_node().label().is_some_and(|l| l.starts_with("tags")))
        .expect("a tags column");
    go(&mut app, 0, tags);
    app.key_press_modifiers(Modifiers::ALT, Key::Enter);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("[1,".into()));
    app.run_ok();
    app.get_by_role_and_label(Role::Button, "Format").click();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    app.run_ok();
    assert_eq!(staged(&app), 1);
    assert!(app.query_by_role_and_label(Role::MultilineTextInput, "tags").is_none(), "it closed");
}

/// Presses ⌘S and gives what comes of it time to.
fn save(app: &mut WorkspaceApp) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::S);
    for _ in 0..20 {
        app.step();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn notes(db: &std::path::Path) -> Option<String> {
    sqlite_column(db, "SELECT notes FROM customers WHERE id = 1")[0].clone()
}

/// ⌘S while a cell is typed in stages it, as ↩ does, then commits (decided 2026-12-26; it did
/// nothing until then), what was typed on its way in the same frame too.
#[test]
fn commit_in_a_cell_takes_what_s_typed() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "customers");
    // Another change goes with it.
    go(&mut app, 1, 8);
    app.key_press(Key::Enter);
    app.run_ok();
    type_in(&mut app, "the second");
    go(&mut app, 0, 8);
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("typed, not ente".into()));
    app.run_ok();
    app.event(Event::Text("red".into()));
    commit(&mut app);
    assert_eq!(notes(&db).as_deref(), Some("typed, not entered"));
    let second = sqlite_column(&db, "SELECT notes FROM customers WHERE id = 2");
    assert_eq!(second, [Some("the second".to_owned())]);
    assert_eq!(staged(&app), 0);
    // The grid has the keys again.
    app.key_press(Key::ArrowDown);
    app.key_press(Key::Enter);
    app.run_ok();
    assert!(app.query_by_label("notes, row 2").is_some());
}

/// Left as it was, there's nothing to stage or commit: the cell closes.
#[test]
fn commit_in_a_cell_left_as_it_was_changes_nothing() {
    let (_fx, db, mut app) = shop();
    sqlite_run(&db, "UPDATE customers SET notes = NULL WHERE id = 1");
    open(&mut app, "customers");
    go(&mut app, 0, 8);
    app.key_press(Key::Enter);
    app.run_ok();
    assert!(app.query_by_label("notes, row 1").is_some());
    save(&mut app);
    assert!(app.query_by_label("notes, row 1").is_none());
    assert_eq!((staged(&app), notes(&db)), (0, None), "still NULL");
}

/// What can't go in stays open to be put right, and nothing's committed without it.
#[test]
fn commit_in_a_cell_that_can_t_go_in_commits_nothing() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("bytes.sqlite3");
    sql_on_file(
        &db,
        "CREATE TABLE raw (id INTEGER PRIMARY KEY, body BLOB, note TEXT);
        INSERT INTO raw VALUES (1, x'00FF', 'one');",
    );
    let mut app = workspace_sized(&db, Theme::Light, Environment::Local, 1.0, egui::vec2(1280.0, 800.0));
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "raw").is_some()
    });
    open(&mut app, "raw");
    go(&mut app, 0, 2);
    app.key_press(Key::Enter);
    app.run_ok();
    type_in(&mut app, "two");
    go(&mut app, 0, 1);
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("0xZZ".into()));
    save(&mut app);
    let now = || sqlite_column(&db, "SELECT hex(body) || ' ' || note FROM raw");
    assert_eq!(now(), [Some("00FF one".to_owned())]);
    assert_eq!(staged(&app), 1);
    assert!(app.query_by_label("body, row 1").is_some(), "still open");
    // Put right, it all goes.
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("0xAB".into()));
    commit(&mut app);
    assert_eq!(now(), [Some("AB two".to_owned())]);
}

/// On Prod it still asks first, with the cell counted.
#[test]
fn commit_in_a_cell_asks_first_on_prod() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("shop.sqlite3");
    shop_file(&db);
    let mut app = workspace_sized(&db, Theme::Light, Environment::Prod, 1.0, egui::vec2(1280.0, 800.0));
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "customers").is_some()
    });
    let before = notes(&db);
    open(&mut app, "customers");
    go(&mut app, 0, 8);
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("for prod".into()));
    save(&mut app);
    assert_eq!((staged(&app), notes(&db)), (1, before));
    wait_for(&mut app, "Commit 1 change");
}

/// A new row waits for what it needs, with what was typed in it staged.
#[test]
fn commit_in_a_new_row_s_cell_fills_it_first() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "plans");
    app.key_press_modifiers(Modifiers::COMMAND, Key::I);
    app.run_ok();
    app.event(Event::Text("team".into()));
    save(&mut app);
    let names = || sqlite_column(&db, "SELECT CAST(count(*) AS TEXT) FROM plans WHERE name = 'team'");
    assert_eq!(names(), [Some("0".to_owned())]);
    wait_for(&mut app, "A new row needs");
    assert_eq!(painted(&app).iter().filter(|(t, ..)| t == "team").count(), 1, "kept in its cell");
}

/// The larger editor: ⌘S stages what's in it and commits. Until 2026-12-26 it committed the other
/// changes behind it, without what was being typed.
#[test]
fn commit_in_the_larger_editor_takes_what_s_typed() {
    let (_fx, db, mut app) = shop();
    open(&mut app, "customers");
    go(&mut app, 1, 8);
    app.key_press(Key::Enter);
    app.run_ok();
    type_in(&mut app, "the second");
    go(&mut app, 0, 8);
    app.key_press_modifiers(Modifiers::ALT, Key::Enter);
    wait_until(&mut app, "the larger editor", |a| {
        a.query_by_role_and_label(Role::MultilineTextInput, "notes").is_some()
    });
    app.get_by_role_and_label(Role::MultilineTextInput, "notes").focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("written large".into()));
    app.run_ok();
    commit(&mut app);
    assert_eq!(notes(&db).as_deref(), Some("written large"));
    let second = sqlite_column(&db, "SELECT notes FROM customers WHERE id = 2");
    assert_eq!(second, [Some("the second".to_owned())]);
    assert!(app.query_by_role_and_label(Role::MultilineTextInput, "notes").is_none(), "closed");
}
