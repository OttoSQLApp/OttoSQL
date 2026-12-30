//! Import (WS-13): a CSV into a table, every row checked first, then written in
//! one transaction; into a new table; a file that isn't UTF-8; over the SQLite
//! shop, whose customers.plan points at plans.name, whose email is unique and
//! whose mrr can't be below 0. The file is set ahead, as the system's dialog
//! can't be answered here.
//!
//! Set `OTTOSQL_RENDER_DIR=/some/dir` to also write PNGs of the dialog.

mod common;

use std::path::{Path, PathBuf};

use common::importing::*;
use common::*;
use egui::{Key, Modifiers, Role, Theme};
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::menu::Command;
use ottosql::model::Environment;

fn shop(environment: Environment) -> (Fixture, PathBuf, WorkspaceApp) {
    shop_scaled(environment, Theme::Light, 1.0)
}

fn shop_scaled(environment: Environment, theme: Theme, scale: f32) -> (Fixture, PathBuf, WorkspaceApp) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("shop.sqlite3");
    shop_file(&db);
    let mut app = workspace_sized(&db, theme, environment, scale, egui::vec2(1200.0, 860.0));
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "customers").is_some()
    });
    (fx, db, app)
}

/// The shop, with what `sql` makes in it too.
fn shop_with(sql: &str) -> (Fixture, PathBuf, WorkspaceApp) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("shop.sqlite3");
    shop_file(&db);
    sqlite_run(&db, sql);
    let mut app = workspace_sized(&db, Theme::Light, Environment::Local, 1.0, egui::vec2(1200.0, 860.0));
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "customers").is_some()
    });
    (fx, db, app)
}

fn column(db: &Path, sql: &str) -> Vec<String> {
    sqlite_column(db, sql).into_iter().map(Option::unwrap_or_default).collect()
}

const SIGNUPS: &str = "email,full_name,plan,signup,country,mrr,notes
noor@sun.io,Noor Haddad,growth,2026-10-01,AE,149,
ines@lab.pt,Inês Costa,premium,2026-10-02,PT,999,
tom@shop.co,Tom Okafor,starter,2026-10-02,NG,n/a,
mei@mail.cn,Mei Lin,scale,2026-10-03,,499,first
luis@corp.mx,Luis Ortega,growth,2026-10-04,MX,\"1,200\",
";

#[test]
fn every_row_is_checked_before_any_goes_in() {
    let (fx, db, mut app) = shop(Environment::Local);
    let path = file(&fx, "october-signups.csv", SIGNUPS.as_bytes());
    import_into(&mut app, "customers", &path);
    wait_for(&mut app, "5 rows · 7 columns · UTF-8 · separated by commas");
    assert!(shows(&app, "Noor Haddad"), "the preview");
    next(&mut app);

    // Matched by name; name isn't, and it can't be NULL.
    wait_for(&mut app, "name isn't in the file, and can't be NULL.");
    assert!(!button_enabled(&app, "Next"));
    choose_in(&mut app, "full_name goes into", "name");
    checked(&mut app);
    assert!(shows(&app, "1 row has 'premium', which plans doesn't"), "looked up in plans");
    assert!(shows(&app, "2 rows aren't numbers: row 4 n/a, row 6 1,200"));
    assert!(shows(&app, "✓ 1 empty, so NULL"), "country");
    assert!(shows(&app, "Not in the file: id, which the database fills in"), "and the rest");
    assert!(!button_enabled(&app, "Next"), "the rows with problems first");
    app.get_by_label("Leave out the 3 rows with problems").click();
    app.run_ok();
    assert!(shows(&app, "2 rows to import"));
    next(&mut app);

    wait_for(&mut app, "Import 2 rows into customers?");
    assert!(shows(
        &app,
        "INSERT INTO \"customers\" (\"email\", \"name\", \"plan\", \"country\", \"mrr\", \"notes\") VALUES"
    ));
    assert!(!shows(&app, "This is a Prod connection"));
    app.get_by_role_and_label(Role::Button, "Import 2 rows").click();
    app.run_ok();
    wait_for(&mut app, "Imported 2 rows into customers");
    assert!(app.query_by_label("Import 2 rows into customers?").is_none(), "closed");
    assert_eq!(
        column(
            &db,
            "SELECT email || ' ' || name || ' ' || ifnull(country, 'NULL') || ' ' || mrr FROM customers WHERE id > 2 ORDER BY id"
        ),
        ["noor@sun.io Noor Haddad AE 149", "mei@mail.cn Mei Lin NULL 499"]
    );
}

#[test]
fn a_row_already_there_stops_it_or_is_updated() {
    let (fx, db, mut app) = shop(Environment::Prod);
    let csv = "email,name,plan,mrr\ngrace@mail.dev,Grace Hopper,scale,999\nada@engine.org,Ada,starter,49\n";
    let path = file(&fx, "again.csv", csv.as_bytes());
    import_into(&mut app, "customers", &path);
    wait_for(&mut app, "2 rows · 4 columns");
    next(&mut app);
    checked(&mut app);
    assert!(shows(&app, "1 is there already: row 2"), "by its email, which is unique");
    assert!(shows(&app, "A row whose email is already there"));
    assert!(!button_enabled(&app, "Next"), "stopping is the default, so it's a problem");
    app.get_by_role_and_label(Role::RadioButton, "Updates it").click();
    app.run_ok();
    checked(&mut app);
    assert!(shows(&app, "1 is there already, and is updated"));
    next(&mut app);
    // Prod's tag after the title, not a banner in words (2026-12-11).
    wait_for(&mut app, "Import 2 rows into customers?");
    assert!(app.query_by_role_and_label(Role::Label, "Prod").is_some(), "the tag");
    assert!(!shows(&app, "This is a Prod connection"));
    assert!(shows(&app, "ON CONFLICT (\"email\") DO UPDATE SET"));
    app.get_by_role_and_label(Role::Button, "Import 2 rows").click();
    wait_for(&mut app, "Imported 2 rows into customers");
    assert!(shows(&app, "1 of them updated"));
    assert_eq!(
        column(&db, "SELECT CAST(mrr AS TEXT) FROM customers WHERE email = 'grace@mail.dev'"),
        ["999"]
    );
    assert_eq!(column(&db, "SELECT CAST(count(*) AS TEXT) FROM customers"), ["3"]);
}

#[test]
fn a_row_the_database_refuses_keeps_nothing_and_is_named() {
    let (fx, db, mut app) = shop(Environment::Local);
    let csv = "email,name,plan,mrr\na@x.io,A,starter,1\nb@x.io,B,starter,-5\n";
    let path = file(&fx, "refused.csv", csv.as_bytes());
    import_into(&mut app, "customers", &path);
    wait_for(&mut app, "2 rows · 4 columns");
    next(&mut app);
    checked(&mut app);
    next(&mut app);
    app.get_by_role_and_label(Role::Button, "Import 2 rows").click();
    wait_for(&mut app, "Row 3 was refused, so nothing was imported");
    assert!(shows(&app, "CHECK constraint failed"), "the database's words");
    assert_eq!(column(&db, "SELECT CAST(count(*) AS TEXT) FROM customers"), ["2"], "a@x.io went too");
    app.get_by_role_and_label(Role::Button, "Back to the columns").click();
    app.run_ok();
    assert!(shows(&app, "2 · Columns"));
}

/// Hex in a file went in as the letters it's written in (until 2026-12-25). On SQLite, whose
/// columns hold anything, what isn't hex is still text, even in a column for bytes.
#[test]
fn bytes_in_a_file_go_in_as_bytes_and_are_looked_up_as_them() {
    let (fx, db, mut app) = shop_with(
        "CREATE TABLE files (id INTEGER PRIMARY KEY, hash BLOB NOT NULL UNIQUE, body BLOB, name TEXT,
                             part_of BLOB REFERENCES files(hash));
         INSERT INTO files VALUES (1, x'AA00', x'01', 'first', NULL);",
    );
    let csv = "hash,body,name,part_of\n\
               0xaa01,0xDEADBEEF,0xAB,0xAA00\n\
               0xAA02,hello,two,\n\
               0xAA03,0x,three,0xFFFF\n\
               0xAA00,0x02,first again,\n";
    let path = file(&fx, "files.csv", csv.as_bytes());
    import_into(&mut app, "files", &path);
    wait_for(&mut app, "4 rows · 4 columns");
    next(&mut app);
    checked(&mut app);
    assert!(shows(&app, "1 row has '0xFFFF', which files doesn't"), "and 0xAA00 is there");
    assert!(shows(&app, "1 is there already: row 5"), "by its hash");
    app.get_by_role_and_label(Role::RadioButton, "Updates it").click();
    app.run_ok();
    checked(&mut app);
    app.get_by_label("Leave out the 1 row with problems").click();
    app.run_ok();
    next(&mut app);
    wait_for(&mut app, "Import 3 rows into files?");
    assert!(shows(&app, "(X'AA01', X'DEADBEEF', '0xAB', X'AA00')"), "what runs");
    app.get_by_role_and_label(Role::Button, "Import 3 rows").click();
    wait_for(&mut app, "Imported 3 rows into files");
    let row = "SELECT quote(hash) || ' ' || quote(body) || ' ' || quote(name) || ' ' || quote(part_of) \
               FROM files ORDER BY hash";
    assert_eq!(
        column(&db, row),
        [
            "X'AA00' X'02' 'first again' NULL",
            "X'AA01' X'DEADBEEF' '0xAB' X'AA00'",
            "X'AA02' 'hello' 'two' NULL"
        ]
    );
}

#[test]
fn into_a_new_table_with_types_from_the_file() {
    let (fx, db, mut app) = shop(Environment::Local);
    let csv = "sku\tprice\tadded\tactive\nA-1\t9.50\t2026-10-01\ttrue\nB-2\t12\t2026-10-02\tfalse\n";
    let path = file(&fx, "stock.tsv", csv.as_bytes());
    let lit = |app: &WorkspaceApp| {
        app.state().workspace.as_ref().unwrap().menu_state(&app.ctx).is_lit(Command::Import)
    };
    assert!(lit(&app), "File → Import… with nothing picked makes a new table");
    app.state_mut().workspace.as_mut().unwrap().import_next_from(path);
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::I);
    app.run_ok();
    wait_for(&mut app, "Import into a new table");
    wait_for(&mut app, "2 rows · 4 columns · UTF-8 · separated by tabs");
    next(&mut app);
    checked(&mut app);
    for (column, type_name) in
        [("sku", "TEXT"), ("price", "NUMERIC"), ("added", "DATE"), ("active", "BOOLEAN")]
    {
        let label = format!("{column} type");
        let combo = app.get_by_role_and_label(Role::ComboBox, &label);
        assert_eq!(combo.accesskit_node().value().as_deref(), Some(type_name), "{column}");
    }
    set_text(&mut app, "Name", "plans");
    assert!(shows(&app, "plans is taken."));
    set_text(&mut app, "Name", "stock");
    next(&mut app);
    wait_for(&mut app, "Import 2 rows into stock?");
    assert!(shows(&app, "CREATE TABLE \"stock\" (\n  \"id\" INTEGER PRIMARY KEY,"));
    app.get_by_role_and_label(Role::Button, "Import 2 rows").click();
    wait_for(&mut app, "Imported 2 rows into stock");
    assert_eq!(
        column(&db, "SELECT id || ' ' || sku || ' ' || price FROM stock ORDER BY id"),
        ["1 A-1 9.5", "2 B-2 12"]
    );
    wait_until(&mut app, "the new table in the list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "stock").is_some()
    });
}

/// Codes keep their zeros, and numbers SQLite would round are kept as text (until 2026-12-26
/// they weren't).
#[test]
fn a_new_table_keeps_codes_and_big_numbers() {
    let (fx, db, mut app) = shop(Environment::Local);
    let csv = "zip,wei,price\n01234,18446744073709551617,1e-07\n98052,5,12.50\n";
    app.state_mut().workspace.as_mut().unwrap().import_next_from(file(&fx, "places.csv", csv.as_bytes()));
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::I);
    app.run_ok();
    wait_for(&mut app, "2 rows · 3 columns");
    next(&mut app);
    checked(&mut app);
    for (column, type_name) in [("zip", "TEXT"), ("wei", "TEXT"), ("price", "NUMERIC")] {
        let label = format!("{column} type");
        let combo = app.get_by_role_and_label(Role::ComboBox, &label);
        assert_eq!(combo.accesskit_node().value().as_deref(), Some(type_name), "{column}");
    }
    next(&mut app);
    app.get_by_role_and_label(Role::Button, "Import 2 rows").click();
    wait_for(&mut app, "Imported 2 rows into places");
    assert_eq!(
        column(&db, "SELECT zip || ' ' || wei || ' ' || (price IN (1e-07, 12.5)) FROM places ORDER BY id"),
        ["01234 18446744073709551617 1", "98052 5 1"]
    );
}

/// A manager who's in the file isn't missing, unless they're left out of it themselves.
#[test]
fn a_row_can_point_at_another_row_of_the_file() {
    let (fx, db, mut app) = shop_with(
        "CREATE TABLE staff (id INTEGER PRIMARY KEY, name TEXT NOT NULL, manager_id INTEGER REFERENCES Staff);
         INSERT INTO staff VALUES (100, 'Barbara', NULL);",
    );
    // Whole, with nothing to leave out: under one in the file, one in the table, and themselves.
    let csv = "id,name,manager_id\n1,Grace,\n2,Alan,1\n3,Ada,2\n4,Tom,100\n5,Mei,5\n";
    import_into(&mut app, "staff", &file(&fx, "staff.csv", csv.as_bytes()));
    wait_for(&mut app, "5 rows · 3 columns");
    next(&mut app);
    checked(&mut app);
    assert!(!shows(&app, "staff doesn't"));
    next(&mut app);
    app.get_by_role_and_label(Role::Button, "Import 5 rows").click();
    wait_for(&mut app, "Imported 5 rows into staff");
    // Nobody's 99, so 11 goes, and 12 who's under them.
    let csv = "id,name,manager_id\n10,Noor,1\n11,Luis,99\n12,Ines,11\n13,Kai,10\n";
    import_into(&mut app, "staff", &file(&fx, "more.csv", csv.as_bytes()));
    wait_for(&mut app, "4 rows · 3 columns");
    next(&mut app);
    checked(&mut app);
    assert!(shows(&app, "2 rows have values staff doesn't: '99', '11'"));
    assert!(!button_enabled(&app, "Next"));
    app.get_by_label("Leave out the 2 rows with problems").click();
    app.run_ok();
    next(&mut app);
    app.get_by_role_and_label(Role::Button, "Import 2 rows").click();
    wait_for(&mut app, "Imported 2 rows into staff");
    assert_eq!(
        column(&db, "SELECT name || ' ' || ifnull(manager_id, '-') FROM staff ORDER BY id"),
        ["Grace -", "Alan 1", "Ada 2", "Tom 100", "Mei 5", "Noor 1", "Kai 10", "Barbara -"]
    );
}

#[test]
fn a_file_that_isn_t_utf_8_is_read_as_windows_1252_when_asked() {
    let (fx, db, mut app) = shop(Environment::Local);
    let path = file(&fx, "excel.csv", b"name,city\nIn\xeas Costa,Lisboa\n");
    import_into(&mut app, "documents", &path);
    wait_for(&mut app, "This file isn't UTF-8");
    assert!(!button_enabled(&app, "Next"), "not until it's read right");
    app.get_by_role_and_label(Role::Button, "Read as Windows-1252").click();
    app.run_ok();
    wait_for(&mut app, "Inês Costa");
    assert!(shows(&app, "Windows-1252, as asked"));
    next(&mut app);
    app.get_by_label("A new table").click();
    app.run_ok();
    checked(&mut app);
    next(&mut app);
    app.get_by_role_and_label(Role::Button, "Import 1 row").click();
    wait_for(&mut app, "Imported 1 row into excel");
    assert_eq!(column(&db, "SELECT name FROM excel"), ["Inês Costa"]);
}

#[test]
fn render_the_import_dialog() {
    let Some(out) = render_dir() else { return };
    for theme in [Theme::Light, Theme::Dark] {
        let name = if theme == Theme::Light { "light" } else { "dark" };
        let (fx, _db, mut app) = shop_scaled(Environment::Prod, theme, 2.0);
        let path = file(&fx, "october-signups.csv", SIGNUPS.as_bytes());
        import_into(&mut app, "customers", &path);
        wait_for(&mut app, "5 rows · 7 columns");
        app.render().unwrap().save(out.join(format!("import-file-{name}.png"))).unwrap();
        next(&mut app);
        checked(&mut app);
        choose_in(&mut app, "full_name goes into", "name");
        checked(&mut app);
        app.render().unwrap().save(out.join(format!("import-columns-{name}.png"))).unwrap();
        app.get_by_label("Leave out the 3 rows with problems").click();
        app.run_ok();
        next(&mut app);
        wait_for(&mut app, "Import 2 rows into customers?");
        app.render().unwrap().save(out.join(format!("import-review-{name}.png"))).unwrap();
        app.get_by_role_and_label(Role::Button, "Back").click();
        app.run_ok();
        app.get_by_label("A new table").click();
        app.run_ok();
        checked(&mut app);
        app.render().unwrap().save(out.join(format!("import-new-{name}.png"))).unwrap();
        let bad = file(&fx, "excel.csv", b"name,city\nIn\xeas Costa,Lisboa\n");
        app.get_by_role_and_label(Role::Button, "Back").click();
        app.run_ok();
        app.state_mut().workspace.as_mut().unwrap().import_next_from(bad);
        app.get_by_role_and_label(Role::Button, "Choose…").click();
        app.run_ok();
        wait_for(&mut app, "This file isn't UTF-8");
        app.render().unwrap().save(out.join(format!("import-encoding-{name}.png"))).unwrap();
    }
}
