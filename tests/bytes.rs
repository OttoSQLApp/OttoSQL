//! Bytes in a table's cells (CHG-11, design/binary-cells.html): they show as hex, take hex and
//! refuse anything else, in the grid, the row panel and the larger editor. Over SQLite files,
//! read back after each commit; the servers' are in `live_workspace.rs`.

mod common;

use std::path::PathBuf;

use common::*;
use egui::accesskit::Invalid;
use egui::{Event, Key, Modifiers, OutputCommand, Role, Theme, Vec2, vec2};
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::model::Environment;

const HEX: &str = "body holds bytes. Type them as hex, such as 0xAB.";

/// A workspace on a new file with what `sql` makes in it.
fn file(sql: &str) -> (Fixture, PathBuf, WorkspaceApp) {
    file_sized(sql, vec2(1280.0, 800.0))
}

fn file_sized(sql: &str, size: Vec2) -> (Fixture, PathBuf, WorkspaceApp) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("files.sqlite3");
    std::fs::File::create(&db).unwrap();
    sqlite_run(&db, sql);
    let app = workspace_sized(&db, Theme::Light, Environment::Local, 1.0, size);
    (fx, db, app)
}

/// Opens a table with its rows and structure read, its cursor `down` rows and `right` columns in.
fn open(app: &mut WorkspaceApp, table: &str, down: usize, right: usize) {
    wait_until(app, "the tables list", |a| a.query_by_role_and_label(Role::ListBoxOption, table).is_some());
    double_click(app, Role::ListBoxOption, table);
    wait_until(app, "the grid", |a| {
        let s = a.state().stats();
        a.query_by_role_and_label(Role::Grid, table).is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
    wait_for_structure(app);
    go(app, table, down, right);
}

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

/// Replaces what's in the box being typed in, and presses `key`.
fn typed(app: &mut WorkspaceApp, text: &str, key: Key) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.key_press(Key::Backspace);
    if !text.is_empty() {
        app.event(Event::Text(text.into()));
    }
    app.run_ok();
    app.key_press(key);
    app.run_ok();
}

/// Opens the cursor's cell and types in it.
fn edit(app: &mut WorkspaceApp, text: &str, key: Key) {
    app.key_press(Key::Enter);
    app.run_ok();
    typed(app, text, key);
}

fn staged(app: &WorkspaceApp) -> usize {
    app.state().workspace.as_ref().unwrap().staged_edits()
}

fn commit(app: &mut WorkspaceApp, table: &str) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::S);
    wait_until(app, "the commit", |a| a.state().workspace.as_ref().unwrap().staged_edits() == 0);
    wait_until(app, "the rows again", |a| {
        let s = a.state().stats();
        a.query_by_role_and_label(Role::Grid, table).is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
}

fn drew(app: &WorkspaceApp, text: &str) -> bool {
    painted(app).iter().any(|(t, ..)| t == text)
}

/// Whether a box is outlined in red.
fn red(app: &WorkspaceApp) -> bool {
    let err = ottosql::theme::Palette::light().err;
    app.output().shapes.iter().any(|s| match &s.shape {
        egui::Shape::Rect(r) => r.stroke.color == err && r.stroke.width == 1.5,
        _ => false,
    })
}

/// A cell's editor: what's typed in it, and whether it's marked as wrong.
fn cell(app: &WorkspaceApp, label: &str) -> Option<(String, bool)> {
    let boxed = app
        .query_by_role_and_label(Role::TextInput, label)
        .or_else(|| app.query_by_role_and_label(Role::MultilineTextInput, label))?;
    let node = boxed.accesskit_node();
    Some((node.value().unwrap_or_default().to_owned(), node.data().invalid() == Some(Invalid::True)))
}

fn copied(app: &WorkspaceApp) -> Option<String> {
    app.output().platform_output.commands.iter().find_map(|c| match c {
        OutputCommand::CopyText(text) => Some(text.clone()),
        _ => None,
    })
}

/// What a column has, row by row, by its bytes: "blob ABCD".
fn kept(db: &std::path::Path, table: &str, column: &str) -> Vec<String> {
    let sql = format!("SELECT typeof({column}) || ' ' || ifnull(hex({column}), '') FROM {table} ORDER BY id");
    sqlite_column(db, &sql).into_iter().flatten().collect()
}

const FILES: &str = "
    CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT, body BLOB);
    INSERT INTO files VALUES (1, 'one', x'DEADBEEF'), (2, 'two', x''), (3, 'three', NULL);
";

/// They showed as `(blob, 4 bytes)`, and what was typed over that was saved as its letters
/// (until 2026-12-24).
#[test]
fn hex_typed_in_a_cell_is_saved_as_its_bytes() {
    let (_fx, db, mut app) = file(FILES);
    open(&mut app, "files", 0, 2);
    assert!(drew(&app, "X'DEADBEEF'") && drew(&app, "X''"), "shown as SQLite writes them");
    for (text, shown, bytes) in [
        ("0xAB", "X'AB'", "AB"),
        ("0xcafe", "X'CAFE'", "CAFE"),
        ("X'0102'", "X'0102'", "0102"),
        ("x'ff'", "X'FF'", "FF"),
        ("0x DE AD", "X'DEAD'", "DEAD"),
        ("0x", "X''", ""),
        ("0x00", "X'00'", "00"),
        ("X''", "X''", ""),
    ] {
        edit(&mut app, text, Key::Enter);
        assert_eq!(cell(&app, "body, row 1"), None, "{text}: closed");
        assert_eq!(staged(&app), 1, "{text}");
        assert!(drew(&app, shown), "{text}: shown as it will be kept");
        app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
        app.run_ok();
        let sql = format!("UPDATE \"files\" SET \"body\" = {shown} WHERE \"id\" = 1;");
        assert!(app.query_by_label(&sql).is_some(), "{text}: {sql}");
        app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
        app.run_ok();
        commit(&mut app, "files");
        assert_eq!(kept(&db, "files", "body"), [&format!("blob {bytes}"), "blob ", "null "], "{text}");
        go(&mut app, "files", 0, 2);
    }
    // In a cell with none yet.
    go(&mut app, "files", 2, 2);
    edit(&mut app, "0xAB", Key::Enter);
    commit(&mut app, "files");
    assert_eq!(kept(&db, "files", "body")[2], "blob AB");
}

/// The same bytes, however they're typed, are no change.
#[test]
fn the_bytes_a_cell_had_unstage_it() {
    let (_fx, _db, mut app) = file(FILES);
    open(&mut app, "files", 0, 2);
    for same in ["0xDEADBEEF", "0xdeadbeef", "x'deadbeef'", "0xDEAD BEEF"] {
        edit(&mut app, same, Key::Enter);
        assert_eq!(staged(&app), 0, "{same}");
        edit(&mut app, "0x01", Key::Enter);
        assert_eq!(staged(&app), 1);
    }
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    assert_eq!(staged(&app), 0);
    assert!(drew(&app, "X'DEADBEEF'"));
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    app.run_ok();
    assert!(drew(&app, "X'01'"));
}

#[test]
fn what_isn_t_hex_keeps_the_cell_open_and_says_why() {
    let (_fx, db, mut app) = file(FILES);
    open(&mut app, "files", 0, 2);
    let label = "body, row 1";
    for (text, why) in [
        ("hello", HEX),
        ("AB", HEX),
        ("0xAG", HEX),
        ("X'AB", HEX),
        ("\\xab", HEX),
        ("", "body holds bytes. Type 0x for an empty value."),
        ("0xABC", "Bytes come in pairs of digits, such as 0x0ABC."),
    ] {
        for key in [Key::Enter, Key::Tab] {
            if cell(&app, label).is_none() {
                app.key_press(Key::Enter);
                app.run_ok();
            }
            typed(&mut app, text, key);
            assert_eq!(cell(&app, label), Some((text.to_owned(), true)), "{text:?} {key:?}");
            assert!(red(&app), "{text:?} {key:?}");
            assert!(app.query_by_label(why).is_some(), "{text:?}: {why}");
            assert_eq!(staged(&app), 0, "{text:?}");
        }
        // It has the keys still, and changing it takes the red off.
        app.event(Event::Text("z".into()));
        app.run_ok();
        assert_eq!(cell(&app, label), Some((format!("{text}z"), false)), "{text:?}");
        assert!(!red(&app), "{text:?}");
    }
    // Put right, it goes in.
    typed(&mut app, "0xABCD", Key::Enter);
    assert_eq!((cell(&app, label), staged(&app)), (None, 1));
    commit(&mut app, "files");
    assert_eq!(kept(&db, "files", "body"), ["blob ABCD", "blob ", "null "]);
}

#[test]
fn escape_or_a_click_elsewhere_puts_the_bytes_back() {
    // Wide enough for its NULL button.
    let (_fx, db, mut app) = file(&FILES.replace("x''", "zeroblob(20)"));
    open(&mut app, "files", 0, 2);
    let label = "body, row 1";

    edit(&mut app, "hello", Key::Enter);
    assert_eq!(cell(&app, label), Some(("hello".into(), true)));
    app.key_press(Key::Escape);
    app.run_ok();
    assert_eq!((cell(&app, label), staged(&app)), (None, 0));
    assert!(drew(&app, "X'DEADBEEF'"));

    // Straight from typing, and from a cell that's red already.
    for refused_first in [false, true] {
        go(&mut app, "files", 0, 2);
        app.key_press(Key::Enter);
        app.run_ok();
        app.key_press_modifiers(Modifiers::COMMAND, Key::A);
        app.event(Event::Text("hello".into()));
        app.run_ok();
        if refused_first {
            app.key_press(Key::Enter);
            app.run_ok();
        }
        let at = painted(&app).into_iter().find(|(t, ..)| t == "three").unwrap().2.center();
        app.event(Event::PointerMoved(at));
        app.run_ok();
        for pressed in [true, false] {
            let button = egui::PointerButton::Primary;
            app.event(Event::PointerButton { pos: at, button, pressed, modifiers: Modifiers::NONE });
            app.run_ok();
        }
        assert_eq!((cell(&app, label), staged(&app)), (None, 0), "{refused_first}");
        assert!(drew(&app, "X'DEADBEEF'") && !drew(&app, "hello"), "{refused_first}");
        assert!(app.query_by_label(HEX).is_some(), "{refused_first}: it says why");
    }
    // NULL still goes in, from its button.
    go(&mut app, "files", 0, 2);
    edit(&mut app, "hello", Key::Enter);
    app.get_by_role_and_label(Role::Button, "Set to NULL").click();
    app.run_ok();
    assert_eq!((cell(&app, label), staged(&app)), (None, 1));
    commit(&mut app, "files");
    assert_eq!(
        kept(&db, "files", "body"),
        ["null ".to_owned(), format!("blob {}", "00".repeat(20)), "null ".into()]
    );
}

/// A column's type doesn't say what's in SQLite's cells: letters stay letters, though they
/// read as bytes would.
#[test]
fn what_a_sqlite_cell_holds_is_how_its_typing_is_read() {
    let (_fx, db, mut app) = file(
        "CREATE TABLE mixed (id INTEGER PRIMARY KEY, words TEXT, loose, body BLOB);
         INSERT INTO mixed VALUES (1, 'X''AB''', 'X''AB''', 'X''AB''');
         INSERT INTO mixed VALUES (2, x'AB', x'AB', x'AB');
         INSERT INTO mixed VALUES (3, NULL, NULL, 'plain');",
    );
    open(&mut app, "mixed", 0, 0);
    // Letters in columns for them.
    for col in [1, 2] {
        go(&mut app, "mixed", 0, col);
        edit(&mut app, "0xCD", Key::Enter);
        go(&mut app, "mixed", 2, col);
        edit(&mut app, "X'CD'", Key::Enter);
    }
    // In the column for bytes, the letters there take letters, and bytes typed as such.
    go(&mut app, "mixed", 0, 3);
    edit(&mut app, "X'AB' and more", Key::Enter);
    go(&mut app, "mixed", 2, 3);
    edit(&mut app, "0xCD", Key::Enter);
    assert_eq!(staged(&app), 6);
    // Bytes stay bytes, whatever their column's for.
    for col in [1, 2, 3] {
        go(&mut app, "mixed", 1, col);
        edit(&mut app, "hello", Key::Enter);
        assert_eq!(staged(&app), 5 + col, "refused");
        typed(&mut app, "0xEF", Key::Enter);
        assert_eq!(staged(&app), 6 + col);
    }
    commit(&mut app, "mixed");
    let text = |s: &str| format!("text {}", s.bytes().map(|b| format!("{b:02X}")).collect::<String>());
    for column in ["words", "loose"] {
        assert_eq!(kept(&db, "mixed", column), [&text("0xCD"), "blob EF", &text("X'CD'")], "{column}");
    }
    assert_eq!(kept(&db, "mixed", "body"), [&text("X'AB' and more"), "blob EF", "blob CD"]);
}

/// Letters that read as the bytes beside them are told apart by the menu's filter too. On a
/// blob it used to look for the words `(blob, 1 bytes)`.
#[test]
fn a_filter_picked_on_a_cell_finds_its_row() {
    let (_fx, _db, mut app) = file(
        "CREATE TABLE mixed (id INTEGER PRIMARY KEY, name TEXT, body BLOB);
         INSERT INTO mixed VALUES (1, 'bytes', x'AB'), (2, 'letters', 'X''AB'''), (3, 'none', x''), (4, 'other', x'CD');",
    );
    open(&mut app, "mixed", 0, 0);
    for (row, condition, left) in [
        ("bytes", "body = X'AB'", &["bytes"][..]),
        ("bytes", "body <> X'AB'", &["letters", "none", "other"]),
        ("letters", "body = 'X''AB'''", &["letters"]),
        ("none", "body = X''", &["none"]),
    ] {
        let cells = painted(&app);
        let on = cells.iter().find(|(t, ..)| t == row).unwrap().2.center().y;
        let at = cells
            .iter()
            .filter(|(t, _, r)| t.starts_with("X'") && (r.center().y - on).abs() < 6.0)
            .map(|(_, _, r)| r.center())
            .next()
            .unwrap();
        app.event(Event::PointerMoved(at));
        app.run_ok();
        for pressed in [true, false] {
            let button = egui::PointerButton::Secondary;
            app.event(Event::PointerButton { pos: at, button, pressed, modifiers: Modifiers::NONE });
        }
        app.run_ok();
        app.get_by_role_and_label(Role::Button, "Filter").click();
        app.run_ok();
        app.get_by_role_and_label(Role::Button, condition).click();
        app.run_ok();
        let names = |a: &WorkspaceApp| {
            let drawn = painted(a);
            ["bytes", "letters", "none", "other"]
                .into_iter()
                .filter(|n| drawn.iter().any(|(t, ..)| t == n))
                .collect::<Vec<_>>()
        };
        wait_until(&mut app, condition, |a| names(a) == left);
        app.get_by_role_and_label(Role::Button, "Clear the filter").click();
        wait_until(&mut app, "every row", |a| names(a).len() == 4);
        for _ in 0..5 {
            app.step();
        }
    }
}

#[test]
fn the_row_panel_takes_bytes_as_the_grid_does() {
    let (_fx, db, mut app) = file(FILES);
    open(&mut app, "files", 0, 2);
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::B);
    app.run_ok();
    let start = |app: &mut WorkspaceApp| {
        app.query_all_by_label("body")
            .find(|n| matches!(n.accesskit_node().role(), Role::Button | Role::Paragraph))
            .expect("body in the row panel")
            .click();
        app.run_ok();
    };
    for key in [Key::Enter, Key::Tab] {
        start(&mut app);
        typed(&mut app, "hello", key);
        assert_eq!(cell(&app, "body"), Some(("hello".into(), true)), "{key:?}");
        assert!(red(&app), "{key:?}");
        assert!(app.query_by_label(HEX).is_some());
        assert_eq!(staged(&app), 0);
        app.event(Event::Text("z".into()));
        app.run_ok();
        assert_eq!(cell(&app, "body"), Some(("helloz".into(), false)), "{key:?}: it has the keys still");
        app.key_press(Key::Escape);
        app.run_ok();
        assert_eq!((cell(&app, "body"), staged(&app)), (None, 0));
    }
    // Another column clicked: put back, and it says why.
    start(&mut app);
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("AB".into()));
    app.run_ok();
    app.query_all_by_label("name")
        .find(|n| matches!(n.accesskit_node().role(), Role::Button | Role::Paragraph))
        .unwrap()
        .click();
    app.run_ok();
    assert_eq!((cell(&app, "body"), staged(&app)), (None, 0));
    assert!(app.query_by_label(HEX).is_some());
    app.key_press(Key::Escape);
    app.run_ok();

    // Closing the panel with it open does the same.
    start(&mut app);
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("0xABC".into()));
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::B);
    app.run_ok();
    assert_eq!(staged(&app), 0);
    assert!(app.query_by_label("Bytes come in pairs of digits, such as 0x0ABC.").is_some());
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::B);
    app.run_ok();

    start(&mut app);
    typed(&mut app, "0xab", Key::Enter);
    assert_eq!((cell(&app, "body"), staged(&app)), (None, 1));
    commit(&mut app, "files");
    assert_eq!(kept(&db, "files", "body"), ["blob AB", "blob ", "null "]);
}

fn open_larger(app: &mut WorkspaceApp) {
    go(app, "files", 0, 2);
    app.key_press_modifiers(Modifiers::ALT, Key::Enter);
    wait_until(app, "the larger editor", |a| {
        a.query_by_role_and_label(Role::MultilineTextInput, "body").is_some()
            && a.query_by_label_contains("Reading the whole value").is_none()
    });
    app.get_by_role_and_label(Role::MultilineTextInput, "body").focus();
    app.run_ok();
}

fn stage_larger(app: &mut WorkspaceApp) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    app.run_ok();
}

#[test]
fn the_larger_editor_takes_bytes_and_says_what_it_can_t() {
    let (_fx, db, mut app) = file(FILES);
    open(&mut app, "files", 0, 2);
    open_larger(&mut app);
    assert!(app.query_by_label("4 bytes · BLOB").is_some());
    // As it opened, it changes nothing.
    stage_larger(&mut app);
    assert_eq!((cell(&app, "body"), staged(&app)), (None, 0));

    open_larger(&mut app);
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("hello".into()));
    app.run_ok();
    stage_larger(&mut app);
    assert_eq!(cell(&app, "body").map(|(text, _)| text).as_deref(), Some("hello"), "still open");
    assert!(app.query_by_label(HEX).is_some());
    assert_eq!(staged(&app), 0);
    app.event(Event::Text("z".into()));
    app.run_ok();
    assert_eq!(cell(&app, "body").unwrap().0, "helloz", "it has the keys still");
    assert!(app.query_by_label(HEX).is_none(), "till it's changed");
    // In lines, as a dump of them is.
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("0xDEAD\nBEEF 01".into()));
    app.run_ok();
    stage_larger(&mut app);
    assert_eq!((cell(&app, "body"), staged(&app)), (None, 1));
    assert!(app.query_by_label("Staged body: 5 bytes").is_some());
    commit(&mut app, "files");
    assert_eq!(kept(&db, "files", "body")[0], "blob DEADBEEF01");

    // One byte, and none.
    for (text, said) in [("0x01", "Staged body: 1 byte"), ("0x", "Staged body: 0 bytes")] {
        go(&mut app, "files", 0, 2);
        open_larger(&mut app);
        app.key_press_modifiers(Modifiers::COMMAND, Key::A);
        app.event(Event::Text(text.into()));
        app.run_ok();
        stage_larger(&mut app);
        assert!(app.query_by_label(said).is_some(), "{said}");
    }
    // NULL is what its button puts in.
    open_larger(&mut app);
    app.get_by_role_and_label(Role::Button, "Set to NULL").click();
    app.run_ok();
    commit(&mut app, "files");
    assert_eq!(kept(&db, "files", "body")[0], "null ");
}

/// A cell shows its first digits; the larger editor reads the rest, and it all goes back.
#[test]
fn long_bytes_open_whole_and_are_saved_whole() {
    let (_fx, db, mut app) = file(
        "CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT, body BLOB);
         INSERT INTO files VALUES (1, 'one', randomblob(499000)), (2, 'more', randomblob(600000));",
    );
    let before = sqlite_column(&db, "SELECT hex(body) FROM files WHERE id = 1")[0].clone().unwrap();
    open(&mut app, "files", 0, 2);
    let start = |hex: &str| format!("X'{}", &hex[..40]);
    assert!(painted(&app).iter().any(|(t, ..)| t.starts_with(&start(&before))), "its first bytes show");
    open_larger(&mut app);
    assert!(app.query_by_label("499,000 bytes · BLOB").is_some());
    assert_eq!(cell(&app, "body").unwrap().0, format!("X'{before}'"));
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text(format!("0x{before}C0DE")));
    app.run_ok();
    stage_larger(&mut app);
    assert!(app.query_by_label("Staged body: 499,002 bytes").is_some());
    commit(&mut app, "files");
    let after = sqlite_column(&db, "SELECT hex(body) FROM files WHERE id = 1")[0].clone().unwrap();
    assert!(after == format!("{before}C0DE"), "saved whole: {} digits", after.len());

    // Longer than it edits: shown, not changed.
    go(&mut app, "files", 1, 2);
    app.key_press_modifiers(Modifiers::ALT, Key::Enter);
    wait_for(&mut app, "It's 600,000 bytes; values over");
}

#[test]
fn a_new_row_takes_bytes_and_a_copy_keeps_them() {
    let (_fx, db, mut app) = file(
        "CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT, body BLOB, loose TEXT, words BLOB, gone BLOB);
         INSERT INTO files VALUES (1, 'one', x'DEADBEEF', x'00FF', 'X''AB''', NULL), (2, 'two', x'', NULL, NULL, NULL);
         CREATE TABLE kept (id INTEGER PRIMARY KEY, name TEXT, body BLOB NOT NULL, note TEXT);
         INSERT INTO kept VALUES (1, 'one', x'01', ''), (2, 'long', randomblob(4000), printf('%.*c', 5000, 'x'));",
    );
    open(&mut app, "files", 0, 1);
    for row in [0, 1] {
        go(&mut app, "files", row, 1);
        app.key_press_modifiers(Modifiers::COMMAND, Key::D);
        app.run_ok();
        assert!(app.query_by_label("Duplicated, but for the key and the unique columns").is_some());
        app.key_press(Key::Escape);
        app.run_ok();
        commit(&mut app, "files");
    }
    for (column, as_first, as_second) in [
        ("body", "blob DEADBEEF", "blob "),
        ("loose", "blob 00FF", "null "),
        ("words", "text 5827414227", "null "),
        ("gone", "null ", "null "),
    ] {
        assert_eq!(kept(&db, "files", column), [as_first, as_second, as_first, as_second], "{column}");
    }

    // One it needs is copied; one too long to have been read whole is asked for.
    open(&mut app, "kept", 1, 1);
    app.key_press_modifiers(Modifiers::COMMAND, Key::D);
    app.run_ok();
    let said = "Duplicated, but for the key, the unique columns and values too long to copy";
    assert!(app.query_by_label(said).is_some());
    assert!(cell(&app, "body, row 1").is_some(), "its editor opens there");
    typed(&mut app, "hello", Key::Enter);
    assert_eq!(cell(&app, "body, row 1"), Some(("hello".into(), true)), "a new row's too");
    typed(&mut app, "0x0203", Key::Enter);
    commit(&mut app, "kept");
    assert_eq!(
        (kept(&db, "kept", "body")[2].as_str(), kept(&db, "kept", "note")[2].as_str()),
        ("blob 0203", "null ")
    );
}

/// Text that isn't UTF-8, which SQLite keeps: the first row's. One like it stopped the whole
/// table from opening (until 2026-12-25).
const GARBLED: &str = "
    CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT, body TEXT);
    INSERT INTO files VALUES (1, 'one', CAST(x'4A6F73E9' AS TEXT)), (2, 'two', 'fine'),
        (3, 'three', 'a' || char(0) || 'b'), (4, 'four', CAST(x'E9' AS TEXT));
";

#[test]
fn text_that_isn_t_utf_8_shows_as_its_bytes_and_can_be_put_right() {
    let (_fx, db, mut app) = file(GARBLED);
    open(&mut app, "files", 0, 2);
    assert!(drew(&app, "X'4A6F73E9'") && drew(&app, "fine") && drew(&app, "X'E9'"));
    // Opened and left as it was, it's no change; nor is it when the same bytes are typed.
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(cell(&app, "body, row 1").unwrap().0, "X'4A6F73E9'");
    app.key_press(Key::Enter);
    app.run_ok();
    go(&mut app, "files", 0, 2);
    edit(&mut app, "0x4a6f73e9", Key::Enter);
    assert_eq!(staged(&app), 0);

    // What begins as bytes and isn't would be saved as those letters.
    go(&mut app, "files", 0, 2);
    for (not, why) in [
        ("X'4A6F73E9", HEX),
        ("0xZZ", HEX),
        ("0x4A6F73E", "Bytes come in pairs of digits, such as 0x04A6F73E."),
    ] {
        edit(&mut app, not, Key::Enter);
        assert_eq!(cell(&app, "body, row 1"), Some((not.into(), true)), "{not}");
        assert!(app.query_by_label(why).is_some(), "{not}");
        assert_eq!(staged(&app), 0, "{not}");
        app.key_press(Key::Escape);
        app.run_ok();
    }

    // As the text it was meant to be, or as that text's bytes.
    edit(&mut app, "José", Key::Enter);
    assert!(drew(&app, "José"));
    go(&mut app, "files", 3, 2);
    edit(&mut app, "0xC3A9", Key::Enter);
    assert!(drew(&app, "é"), "bytes that are text show as that");
    assert_eq!(staged(&app), 2);
    commit(&mut app, "files");
    assert_eq!(kept(&db, "files", "body"), ["text 4A6F73C3A9", "text 66696E65", "text 610062", "text C3A9"]);
}

/// A cell of it can be emptied, and one put back.
#[test]
fn text_that_isn_t_utf_8_can_be_null_and_come_back() {
    let (_fx, db, mut app) = file(GARBLED);
    open(&mut app, "files", 0, 2);
    app.key_press_modifiers(Modifiers::ALT, Key::Backspace);
    app.run_ok();
    assert_eq!(staged(&app), 1);
    assert!(!drew(&app, "X'4A6F73E9'"));
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    assert_eq!(staged(&app), 0);
    assert!(drew(&app, "X'4A6F73E9'"));
    edit(&mut app, "0xFF", Key::Enter);
    assert!(drew(&app, "X'FF'"));
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    assert!(drew(&app, "X'4A6F73E9'"));
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    app.run_ok();
    commit(&mut app, "files");
    assert_eq!(kept(&db, "files", "body")[0], "text FF", "still text, as it was");
}

/// The larger editor has it all, and what's past where a cell is cut can be what isn't text.
#[test]
fn the_larger_editor_opens_text_that_isn_t_utf_8() {
    let (_fx, db, mut app) = file(
        "CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT, body TEXT);
         INSERT INTO files VALUES (1, 'short', CAST(x'4A6F73E9' AS TEXT)),
             (2, 'further on', CAST(CAST(printf('%.*c', 9000, 'x') AS BLOB) || x'E9' AS TEXT)),
             (3, 'zero', 'a' || char(0) || 'b'),
             (4, 'long zero', 'a' || char(0) || printf('%.*c', 9000, 'x'));",
    );
    // `||` makes text of it, whose bytes are the same.
    let before = kept(&db, "files", "body");
    assert!(before[1].starts_with("text 7878") && before[1].ends_with("78E9"));
    open(&mut app, "files", 0, 2);
    let larger = |app: &mut WorkspaceApp, row: usize| {
        go(app, "files", row, 2);
        app.key_press_modifiers(Modifiers::ALT, Key::Enter);
        wait_until(app, "the larger editor", |a| {
            a.query_by_role_and_label(Role::MultilineTextInput, "body").is_some()
                && a.query_by_label_contains("Reading the whole value").is_none()
        });
        app.get_by_role_and_label(Role::MultilineTextInput, "body").focus();
        app.run_ok();
    };
    let long = format!("X'{}E9'", "78".repeat(9000));
    let after_zero = format!("a\0{}", "x".repeat(9000));
    for (row, about, text) in [
        (0, "4 bytes · TEXT", "X'4A6F73E9'"),
        (1, "9,001 bytes · TEXT", long.as_str()),
        (2, "3 characters · TEXT", "a\0b"),
        (3, "9,002 characters · TEXT", after_zero.as_str()),
    ] {
        larger(&mut app, row);
        assert!(app.query_by_label(about).is_some(), "{about}");
        assert!(cell(&app, "body").unwrap().0 == text, "{about}");
        stage_larger(&mut app);
        assert_eq!((cell(&app, "body"), staged(&app)), (None, 0), "{about}: as it opened");
    }
    for (row, text, said) in
        [(0, "0x4A6F73C3A9", "Staged body: 4 characters"), (1, "0xE9E9", "Staged body: 2 bytes")]
    {
        larger(&mut app, row);
        app.key_press_modifiers(Modifiers::COMMAND, Key::A);
        app.event(Event::Text("0x4A6".into()));
        app.run_ok();
        stage_larger(&mut app);
        assert!(app.query_by_label("Bytes come in pairs of digits, such as 0x04A6.").is_some());
        app.key_press_modifiers(Modifiers::COMMAND, Key::A);
        app.event(Event::Text(text.into()));
        app.run_ok();
        stage_larger(&mut app);
        assert!(app.query_by_label(said).is_some(), "{said}");
    }
    commit(&mut app, "files");
    let after = kept(&db, "files", "body");
    assert_eq!((after[0].as_str(), after[1].as_str()), ("text 4A6F73C3A9", "text E9E9"));
    assert!(after[2..] == before[2..]);
}

#[test]
fn a_copy_of_a_row_keeps_text_that_isn_t_utf_8() {
    let (_fx, db, mut app) = file(GARBLED);
    open(&mut app, "files", 0, 1);
    for row in [0, 2] {
        go(&mut app, "files", row, 1);
        app.key_press_modifiers(Modifiers::COMMAND, Key::D);
        app.run_ok();
        app.key_press(Key::Escape);
        app.run_ok();
        commit(&mut app, "files");
    }
    let kept = kept(&db, "files", "body");
    assert_eq!((kept[4].as_str(), kept[5].as_str()), ("text 4A6F73E9", "text 610062"));
}

/// Picks a condition from a cell's menu, and says which names are left.
fn left_by(app: &mut WorkspaceApp, shown: &str, condition: &str, names: &[&str]) -> Vec<String> {
    let at = painted(app).into_iter().find(|(t, ..)| t == shown).expect(shown).2.center();
    app.event(Event::PointerMoved(at));
    app.run_ok();
    for pressed in [true, false] {
        let button = egui::PointerButton::Secondary;
        app.event(Event::PointerButton { pos: at, button, pressed, modifiers: Modifiers::NONE });
    }
    app.run_ok();
    app.get_by_role_and_label(Role::Button, "Filter").click();
    app.run_ok();
    app.get_by_role_and_label(Role::Button, condition).click();
    app.run_ok();
    let on = |a: &WorkspaceApp| -> Vec<String> {
        let drawn = painted(a);
        names.iter().filter(|n| drawn.iter().any(|(t, ..)| t == *n)).map(|n| (*n).to_owned()).collect()
    };
    wait_until(app, condition, |a| on(a).len() < names.len());
    let left = on(app);
    app.get_by_role_and_label(Role::Button, "Clear the filter").click();
    wait_until(app, "every row", |a| on(a).len() == names.len());
    for _ in 0..5 {
        app.step();
    }
    left
}

#[test]
fn a_filter_picked_on_text_that_isn_t_utf_8_finds_its_row() {
    // Beside it, the bytes it is and the letters it shows as.
    let (_fx, db, mut app) = file(
        "CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT, body TEXT);
         INSERT INTO files VALUES (1, 'bytes', x'E8'), (2, 'letters', 'X''E9'''),
             (3, 'odd', CAST(x'E9' AS TEXT)), (4, 'same bytes', x'E9');",
    );
    open(&mut app, "files", 0, 0);
    let names = ["bytes", "letters", "odd", "same bytes"];
    app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowDown);
    app.run_ok();
    // The first drawn is the letters'.
    assert_eq!(left_by(&mut app, "X'E9'", "body = 'X''E9'''", &names), ["letters"]);
    sqlite_run(&db, "DELETE FROM files WHERE id = 2");
    app.key_press_modifiers(Modifiers::COMMAND, Key::R);
    let names = ["bytes", "odd", "same bytes"];
    wait_until(&mut app, "one row fewer", |a| !drew(a, "letters") && drew(a, "odd"));
    for _ in 0..20 {
        app.step();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(left_by(&mut app, "X'E9'", "body = CAST(X'E9' AS TEXT)", &names), ["odd"]);
    assert_eq!(left_by(&mut app, "X'E9'", "body <> CAST(X'E9' AS TEXT)", &names), ["bytes", "same bytes"]);
}

/// Bytes as a primary key, as an app that keeps UUIDs so has: the table didn't open at all.
const KEYED: &str = "
    CREATE TABLE people (id BLOB PRIMARY KEY, name TEXT);
    CREATE TABLE visits (id BLOB PRIMARY KEY, person BLOB REFERENCES people(id) ON DELETE CASCADE, note TEXT);
    INSERT INTO people VALUES (x'FF00112233445566778899AABBCCDDEE', 'Ada'), (x'6162', 'Grace'), ('ab', 'Alan');
    INSERT INTO visits VALUES (x'80', x'FF00112233445566778899AABBCCDDEE', 'first'), (x'81', x'6162', 'second'),
        (x'82', x'FF00112233445566778899AABBCCDDEE', 'third'), (x'83', 'ab', 'fourth');
";

#[test]
fn a_table_whose_key_is_bytes_is_read_and_changed_by_it() {
    let (_fx, db, mut app) = file(KEYED);
    let names = |table: &str, column: &str| -> Vec<String> {
        sqlite_column(&db, &format!("SELECT {column} FROM {table} ORDER BY {column}"))
            .into_iter()
            .flatten()
            .collect()
    };
    open(&mut app, "people", 1, 1);
    // The text is before the bytes, as SQLite sorts them.
    assert!(drew(&app, "X'6162'") && drew(&app, "X'FF00112233445566778899AABBCCDDEE'") && drew(&app, "ab"));
    edit(&mut app, "Grace H", Key::Enter);
    commit(&mut app, "people");
    assert_eq!(names("people", "name"), ["Ada", "Alan", "Grace H"], "not the row whose key is the text");

    // The larger editor says which row it is.
    go(&mut app, "people", 2, 1);
    app.key_press_modifiers(Modifiers::ALT, Key::Enter);
    app.run_ok();
    assert!(app.query_by_label("· people, id X'FF00112233445566778899AABBCCDDEE'").is_some());
    app.key_press(Key::Escape);
    app.run_ok();

    // Deleting one, the preview counts what points at it.
    go(&mut app, "people", 2, 1);
    app.key_press_modifiers(Modifiers::COMMAND, Key::Backspace);
    app.run_ok();
    assert_eq!(staged(&app), 1);
    app.get_by_role_and_label(Role::Button, "Preview SQL").click();
    app.run_ok();
    wait_until(&mut app, "the count", |a| a.query_by_label_contains("2 rows in visits point").is_some());
    app.key_press(Key::Escape);
    app.run_ok();
    commit(&mut app, "people");
    assert_eq!(names("people", "name"), ["Alan", "Grace H"]);
    assert_eq!(names("visits", "note"), ["fourth", "second"]);
}

/// A foreign key's link in the row panel goes to the row by its bytes, or by text that isn't
/// UTF-8.
#[test]
fn a_key_of_bytes_is_followed_to_its_row() {
    let (_fx, _db, mut app) = file(&format!(
        "{KEYED}
         INSERT INTO people VALUES (CAST(x'E9' AS TEXT), 'Edsger'), (x'E9', 'Barbara');
         INSERT INTO visits VALUES (x'84', CAST(x'E9' AS TEXT), 'fifth');"
    ));
    open(&mut app, "visits", 0, 1);
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::B);
    app.run_ok();
    for (row, filter, name) in [
        (0, "id = X'FF00112233445566778899AABBCCDDEE'", "Ada"),
        (1, "id = X'6162'", "Grace"),
        (3, "id = 'ab'", "Alan"),
        (4, "id = CAST(X'E9' AS TEXT)", "Edsger"),
    ] {
        open(&mut app, "visits", row, 1);
        app.get_by_role_and_label(Role::Link, "→ people.id").click();
        app.run_ok();
        wait_until(&mut app, name, |a| {
            let bar = a.query_by_role_and_label(Role::TextInput, "WHERE");
            let bar = bar.and_then(|bar| bar.accesskit_node().value());
            a.state().workspace.as_ref().unwrap().active_tab() == Some("people")
                && bar.as_deref() == Some(filter)
                && drew(a, name)
        });
        let others = ["Ada", "Grace", "Alan", "Edsger", "Barbara"].into_iter().filter(|n| drew(&app, n));
        assert_eq!(others.collect::<Vec<_>>(), [name]);
    }
}

/// A cell and a query's results write them so they can go in a query; files have them as `0x…`,
/// as they did.
#[test]
fn bytes_are_copied_as_sqlite_writes_them_and_exported_as_before() {
    let (_fx, _db, mut app) = file(FILES);
    open(&mut app, "files", 0, 2);
    let copy_event = |app: &mut WorkspaceApp| {
        app.event(Event::Copy);
        app.step();
        copied(app)
    };
    assert_eq!(copy_event(&mut app).as_deref(), Some("X'DEADBEEF'\n"));
    // Which pastes in another cell as those bytes, its line's end and all.
    go(&mut app, "files", 2, 2);
    edit(&mut app, "X'DEADBEEF'\n", Key::Enter);
    assert_eq!(staged(&app), 1);
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();

    // Copied as rows for a file, from the menu.
    go(&mut app, "files", 0, 2);
    for (format, wanted) in [
        ("CSV", "body\n0xDEADBEEF\n"),
        ("JSON", "[\n  {\"body\": \"0xDEADBEEF\"}\n]\n"),
        ("SQL INSERT", "INSERT INTO \"files\" (\"body\") VALUES\n  (X'DEADBEEF');\n"),
    ] {
        let at = painted(&app).into_iter().find(|(t, ..)| t == "X'DEADBEEF'").unwrap().2.center();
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
        app.step();
        let text = (0..5).find_map(|_| {
            copied(&app).or_else(|| {
                app.step();
                None
            })
        });
        assert_eq!(text.as_deref(), Some(wanted), "{format}");
        app.run_ok();
    }

    // A query's results, on the screen and as fetched into a file.
    app.key_press_modifiers(Modifiers::COMMAND, Key::T);
    app.run_ok();
    app.get_by_label("SQL editor").focus();
    app.run_ok();
    app.event(Event::Text("SELECT id, body FROM files ORDER BY id".into()));
    app.run_ok();
    app.key_press(Key::Escape);
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    wait_until(&mut app, "the query's rows", |a| drew(a, "X'DEADBEEF'") && drew(a, "X''"));
    app.get_by_role_and_label(Role::Button, "Export…").click();
    app.run_ok();
    wait_for(&mut app, "Export the result");
    let preview = "id,body\n1,0xDEADBEEF\n2,0x\n3,\n";
    wait_until(&mut app, "the preview", |a| painted(a).iter().any(|(t, ..)| t.contains(preview.trim_end())));
    app.get_by_role_and_label(Role::Button, "Copy").click();
    let mut text = None;
    for _ in 0..500 {
        app.step();
        text = copied(&app);
        if text.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(text.as_deref(), Some(preview));
}

/// Each row says which of its values are bytes, which takes a long expression on a wide table.
#[test]
fn a_table_of_a_great_many_columns_opens() {
    let columns: Vec<String> = (0..1500).map(|i| format!("c{i} BLOB")).collect();
    let (_fx, db, mut app) = file(&format!(
        "CREATE TABLE wide (id INTEGER PRIMARY KEY, {});
         INSERT INTO wide (id, c0, c1, c1499) VALUES (1, x'AB', 'letters', x'CD');",
        columns.join(", ")
    ));
    open(&mut app, "wide", 0, 1);
    assert!(drew(&app, "X'AB'") && drew(&app, "letters"));
    edit(&mut app, "0xEF", Key::Enter);
    // And the last, a thousand and more along.
    app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowRight);
    app.run_ok();
    assert!(drew(&app, "X'CD'"));
    edit(&mut app, "hello", Key::Enter);
    assert_eq!(staged(&app), 1, "refused there too");
    typed(&mut app, "0x01", Key::Enter);
    commit(&mut app, "wide");
    assert_eq!(kept(&db, "wide", "c0"), ["blob EF"]);
    assert_eq!(kept(&db, "wide", "c1499"), ["blob 01"]);
}

/// A cell, the row panel and the larger editor with something that isn't bytes typed in them.
/// `OTTOSQL_RENDER_DIR=/tmp/r cargo test --test bytes render`.
#[test]
fn render_what_isn_t_bytes() {
    let Some(dir) = render_dir() else { return };
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let fx = Fixture::new();
        let db = fx.dir.path().join("files.sqlite3");
        std::fs::File::create(&db).unwrap();
        sqlite_run(
            &db,
            "CREATE TABLE files (id INTEGER PRIMARY KEY, name TEXT, body BLOB, sha256 BLOB);
             INSERT INTO files VALUES
                 (1, 'logo.png', x'89504E470D0A1A0A0000000D49484452', x'5F2B7C9E'),
                 (2, 'empty.txt', x'', x'E3B0C442'),
                 (3, 'notes.md', 'plain words', NULL),
                 (4, 'icon.ico', x'000001000100', x'9C1185A5');",
        );
        let mut app = workspace_sized(&db, theme, Environment::Local, 2.0, vec2(1100.0, 640.0));
        open(&mut app, "files", 0, 2);
        let save = |app: &mut WorkspaceApp, what: &str| {
            app.event(Event::PointerGone);
            app.run_ok();
            app.render().unwrap().save(dir.join(format!("bytes-{what}-{name}.png"))).unwrap();
        };
        save(&mut app, "shown");
        edit(&mut app, "hello", Key::Enter);
        save(&mut app, "refused");
        app.key_press(Key::Escape);
        app.run_ok();
        app.key_press_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::B);
        app.run_ok();
        app.query_all_by_label("body")
            .find(|n| matches!(n.accesskit_node().role(), Role::Button | Role::Paragraph))
            .unwrap()
            .click();
        app.run_ok();
        typed(&mut app, "0xABC", Key::Enter);
        save(&mut app, "refused-row-panel");
        app.key_press(Key::Escape);
        app.run_ok();
        app.key_press_modifiers(Modifiers::COMMAND | Modifiers::ALT, Key::B);
        app.run_ok();
        open_larger(&mut app);
        app.key_press_modifiers(Modifiers::COMMAND, Key::A);
        app.event(Event::Text("hello".into()));
        app.run_ok();
        stage_larger(&mut app);
        save(&mut app, "refused-larger-editor");
    }
}
