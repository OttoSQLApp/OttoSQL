//! A connection opened read-only (CONN-16, design/read-only.html, C): the window
//! says so after the environment's tag and stops offering changes, wherever one
//! could be asked for; SQL in a query tab still runs, and SQLite refuses what
//! would change the file. Each test does the same on a connection that can
//! change things, or having nothing to offer would pass for it.
//!
//! Set `OTTOSQL_RENDER_DIR=/some/dir` as well to write PNGs.

mod common;

use std::path::{Path, PathBuf};

use common::*;
use egui::{Event, Key, Modifiers, Role, Theme};
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::menu::{Command, MenuState};
use ottosql::model::{Draft, Driver};

const SAYS: &str = "This connection is read-only. Untick Read-only in Connections to edit.";

/// The shop, its box ticked or not, in a window of `size`.
fn shop_in(read_only: bool, theme: Theme, scale: f32, size: egui::Vec2) -> (Fixture, PathBuf, WorkspaceApp) {
    shop_named("shop", read_only, theme, scale, size)
}

fn shop_named(
    name: &str,
    read_only: bool,
    theme: Theme,
    scale: f32,
    size: egui::Vec2,
) -> (Fixture, PathBuf, WorkspaceApp) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("shop.sqlite3");
    shop_file(&db);
    let mut draft = Draft::new();
    draft.name = name.into();
    draft.set_driver(Driver::Sqlite);
    draft.path = db.display().to_string();
    draft.read_only = read_only;
    let mut app = workspace_with(draft.to_config(false).unwrap(), None, theme, scale, size);
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "plans").is_some()
    });
    (fx, db, app)
}

fn shop(read_only: bool) -> (Fixture, PathBuf, WorkspaceApp) {
    shop_in(read_only, Theme::Light, 1.0, egui::vec2(1280.0, 800.0))
}

/// Opens a table and gives its grid focus, its structure read too.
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

fn to_structure(app: &mut WorkspaceApp) {
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::D);
    app.run_ok();
    wait_until(app, "the structure", |a| said(a, "COLUMNS"));
}

fn staged(app: &WorkspaceApp) -> usize {
    app.state().workspace.as_ref().unwrap().staged_edits()
}

fn menus(app: &WorkspaceApp) -> MenuState {
    app.state().workspace.as_ref().unwrap().menu_state(&app.ctx)
}

fn said(app: &WorkspaceApp, text: &str) -> bool {
    painted(app).iter().any(|(t, ..)| t.contains(text))
}

/// The names of what can be pressed, that begin with one of `starts`.
fn buttons(app: &WorkspaceApp, starts: &[&str]) -> Vec<String> {
    let mut found: Vec<String> = app
        .query_all_by_role(Role::Button)
        .filter_map(|b| b.accesskit_node().label())
        .filter(|label| starts.iter().any(|s| label.starts_with(s)))
        .collect();
    found.sort();
    found
}

/// The clock stands still while the clicks go in, as [`double_click`] has it.
fn double_click_at(app: &mut WorkspaceApp, pos: egui::Pos2) {
    let button = egui::PointerButton::Primary;
    app.event(Event::PointerMoved(pos));
    for pressed in [true, false, true, false] {
        app.event(Event::PointerButton { pos, button, pressed, modifiers: Modifiers::NONE });
    }
    let now = app.ctx.input(|i| i.time);
    app.input_mut().time = Some(now);
    app.step();
    app.input_mut().time = None;
    app.run_ok();
}

/// The rows' menu keys, as the grid takes them.
fn press_every_change(app: &mut WorkspaceApp) {
    use ottosql::menu;
    for command in [Command::SetNull, Command::DeleteRows, Command::DuplicateRow, Command::AddRow] {
        if let Some(key) = command.shortcut() {
            app.event(menu::key_press(key));
            app.run_ok();
        }
    }
    app.event(Event::Paste("pasted".into()));
    app.run_ok();
    app.event(Event::Text("typed".into()));
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press(Key::Escape);
    app.run_ok();
}

#[test]
fn the_window_says_so_and_only_when_it_is() {
    let (_fx, _db, app) = shop(true);
    let (word, _, at) = painted(&app).into_iter().find(|(t, ..)| t == "Read-only").expect("in the toolbar");
    let tag = painted(&app).into_iter().find(|(t, ..)| t == "LOCAL").expect("the tag").2;
    assert!(at.left() > tag.right() && (at.center().y - tag.center().y).abs() < 3.0, "{word} after the tag");
    let (_fx, _db, app) = shop(false);
    assert!(!said(&app, "Read-only"), "not on a connection that can change things");
}

/// In a narrow window, beside a long name, the word gives way, then the lock;
/// neither runs under the buttons.
#[test]
fn the_word_never_runs_into_the_buttons() {
    let long = "the shop's own copy of last month's orders, from before";
    let longer = format!("{long} the move");
    // Its width, and what's left of the lock and the word there.
    for (width, name, lock, worded) in [
        (760.0, "shop", true, true),
        (760.0, long, true, false),
        (760.0, longer.as_str(), false, false),
        (1280.0, longer.as_str(), true, true),
    ] {
        let (_fx, _db, app) = shop_named(name, true, Theme::Light, 1.0, egui::vec2(width, 600.0));
        let sql = app.get_by_label("New query").rect();
        let mark = app.query_by_role_and_label(Role::Label, "Read-only").map(|m| m.rect());
        let word = painted(&app).into_iter().find(|(t, ..)| t == "Read-only").map(|(.., at)| at);
        assert_eq!((mark.is_some(), word.is_some()), (lock, worded), "{width} {name}: {mark:?}");
        for at in mark.into_iter().chain(word) {
            assert!(at.right() + 6.0 <= sql.left(), "{width} {name}: {at:?} {sql:?}");
        }
    }
}

/// As someone makes one: tick the box in Connections, and connect.
#[test]
fn ticking_the_box_in_connections_makes_one() {
    let (_fx, mut app) = app_with_sample();
    let word = |app: &App| painted(app).iter().filter(|(t, ..)| t == "Read-only").count();
    assert_eq!(app.query_all_by_role_and_label(Role::CheckBox, "Read-only").count(), 1);
    app.get_by_role_and_label(Role::CheckBox, "Read-only").click();
    app.run_ok();
    app.get_by_label("Connect").click();
    wait_until(&mut app, "the workspace", |a| a.state().window_count() == 1);
    wait_until(&mut app, "its tables", |a| a.query_by_role_and_label(Role::ListBoxOption, "plans").is_some());
    assert_eq!(word(&app), 1, "in the toolbar");
    double_click(&mut app, Role::ListBoxOption, "plans");
    wait_until(&mut app, "the rows", |a| painted(a).iter().any(|(t, ..)| t == "starter"));
    assert!(app.query_by_label("Insert").is_none());
}

#[test]
fn rows_are_only_to_read() {
    let (_fx, db, mut app) = shop(true);
    let before = std::fs::read(&db).unwrap();
    open(&mut app, "plans");
    assert!(app.query_by_label("Insert").is_none(), "no + Insert");
    assert!(app.query_by_label("Where").is_some() || app.query_by_label_contains("Where").is_some());
    press_every_change(&mut app);
    assert_eq!(staged(&app), 0, "nothing staged by any key");
    assert!(app.query_by_label_contains("Commit").is_none(), "so nothing to commit");
    // Why, where a view says it.
    app.get_by_role_and_label(Role::Grid, "plans").focus();
    app.event(ottosql::menu::key_press(Command::AddRow.shortcut().unwrap()));
    app.run_ok();
    assert!(said(&app, SAYS), "the status bar says why");
    assert_eq!(std::fs::read(&db).unwrap(), before, "the file's as it was");

    // The same keys stage changes where they can.
    let (_fx, _db, mut app) = shop(false);
    open(&mut app, "plans");
    assert!(app.query_by_label("Insert").is_some());
    press_every_change(&mut app);
    assert!(staged(&app) > 0, "the keys do something elsewhere");
}

/// By Enter, and by a double-click, as on a view; and the cell stays shut.
#[test]
fn a_cell_says_why_it_doesn_t_open() {
    for click in [false, true] {
        let (_fx, _db, mut app) = shop(true);
        open(&mut app, "plans");
        let boxes = app.query_all_by_role(Role::TextInput).count();
        if click {
            let at = painted(&app).into_iter().find(|(t, ..)| t == "starter").unwrap().2.center();
            double_click_at(&mut app, at);
        } else {
            app.key_press(Key::Enter);
            app.run_ok();
        }
        assert!(said(&app, SAYS), "clicked: {click}");
        assert_eq!(
            app.query_all_by_role(Role::TextInput).count(),
            boxes,
            "clicked: {click}: no box to type in"
        );
        assert_eq!(staged(&app), 0);
    }
}

#[test]
fn structure_is_only_to_read() {
    let changes = ["Add ", "Drop ", "Edit ", "Change "];
    let (_fx, _db, mut app) = shop(false);
    open(&mut app, "customers");
    to_structure(&mut app);
    let offered = buttons(&app, &changes);
    assert!(!offered.is_empty() && said(&app, "Drag a row"), "elsewhere: {offered:?}");

    let (_fx, _db, mut app) = shop(true);
    open(&mut app, "customers");
    to_structure(&mut app);
    assert_eq!(buttons(&app, &changes), Vec::<String>::new());
    assert!(!said(&app, "Drag a row"), "no word of moving columns");
    // A double-click on a column's name doesn't open it.
    let named: Vec<_> = painted(&app).into_iter().filter(|(t, ..)| t == "email").collect();
    for (.., at) in named {
        double_click_at(&mut app, at.center());
    }
    assert_eq!(staged(&app), 0);
    assert!(
        app.query_all_by_role(Role::TextInput)
            .all(|t| t.accesskit_node().value().as_deref() != Some("email"))
    );
}

#[test]
fn a_table_s_menu_is_a_view_s() {
    let items = ["Import into…", "Rename…", "Truncate…", "Delete…"];
    for read_only in [true, false] {
        let (_fx, _db, mut app) = shop(read_only);
        app.get_by_role_and_label(Role::ListBoxOption, "plans").click_secondary();
        app.run_ok();
        assert!(app.query_by_label("Export…").is_some(), "{read_only}: it can always be exported");
        for item in items {
            assert_eq!(app.query_by_label(item).is_none(), read_only, "{read_only}: {item}");
        }
    }
}

/// What the menu bar offers, on the Data and Structure of a table in front, and
/// what each item does if it's chosen all the same.
#[test]
fn the_menu_bar_greys_out_what_changes_something() {
    let rows =
        [Command::AddRow, Command::DuplicateRow, Command::DeleteRows, Command::SetNull, Command::SetEmpty];
    let tables = [
        Command::Import,
        Command::NewTable,
        Command::RenameTable,
        Command::TruncateTable,
        Command::DeleteTable,
    ];
    let parts = [Command::AddColumn, Command::AddIndex, Command::AddForeignKey, Command::AddCheck];
    for read_only in [true, false] {
        let (_fx, _db, mut app) = shop(read_only);
        open(&mut app, "plans");
        app.key_press(Key::ArrowDown);
        app.run_ok();
        let data = menus(&app);
        for command in rows.into_iter().chain(tables) {
            assert_eq!(data.is_lit(command), !read_only, "{read_only}: {command:?}");
        }
        for command in [Command::Export, Command::Filters, Command::NewQuery, Command::Refresh, Command::Copy]
        {
            assert!(data.is_lit(command), "{read_only}: {command:?} only reads");
        }
        to_structure(&mut app);
        let structure = menus(&app);
        for command in parts {
            assert_eq!(structure.is_lit(command), !read_only, "{read_only}: {command:?}");
        }
    }
    // Chosen anyway, by whatever route, each does nothing but say why.
    let (_fx, _db, mut app) = shop(true);
    open(&mut app, "plans");
    let tabs = app.query_all_by_role(Role::Tab).count();
    for command in tables.into_iter().skip(1).chain(parts) {
        let ctx = app.ctx.clone();
        app.state_mut().workspace.as_mut().unwrap().menu_command(command, &ctx);
        app.run_ok();
        assert_eq!(app.query_all_by_role(Role::Tab).count(), tabs, "{command:?} opened a tab");
        assert!(app.query_by_label("Cancel").is_none(), "{command:?} opened a dialog");
    }
    assert_eq!(staged(&app), 0);
    // Import's key asks for no file.
    app.event(ottosql::menu::key_press(Command::Import.shortcut().unwrap()));
    app.run_ok();
    assert!(said(&app, SAYS));
}

#[test]
fn an_empty_table_offers_no_way_to_fill_it() {
    for read_only in [true, false] {
        let fx = Fixture::new();
        let db = fx.dir.path().join("empty.sqlite3");
        sqlite_file(&db);
        let mut draft = Draft::new();
        draft.name = "empty".into();
        draft.set_driver(Driver::Sqlite);
        draft.path = db.display().to_string();
        draft.read_only = read_only;
        let config = draft.to_config(false).unwrap();
        let mut app = workspace_with(config, None, Theme::Light, 1.0, egui::vec2(1280.0, 800.0));
        wait_until(&mut app, "the tables list", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, "orders").is_some()
        });
        double_click(&mut app, Role::ListBoxOption, "orders");
        wait_until(&mut app, "the note", |a| said(a, "This table is empty."));
        app.run_ok();
        assert_eq!(app.query_by_label("Insert Row").is_none(), read_only, "{read_only}");
        assert_eq!(app.query_by_label("Import…").is_none(), read_only, "{read_only}");
    }
}

/// SQL is the person's own: it runs, and SQLite refuses what would change the file.
#[test]
fn a_query_tab_reads_and_sqlite_refuses_a_change() {
    let (_fx, db, mut app) = shop(true);
    let before = std::fs::read(&db).unwrap();
    let run = |app: &mut WorkspaceApp, sql: &str, shows: &str| {
        app.key_press_modifiers(Modifiers::COMMAND, Key::T);
        app.run_ok();
        app.event(Event::Text(sql.into()));
        app.run_ok();
        app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
        wait_until(app, shows, |a| said(a, shows));
    };
    run(&mut app, "SELECT 'it reads' AS said", "it reads");
    run(&mut app, "DELETE FROM plans", "attempt to write a readonly database");
    assert_eq!(std::fs::read(&db).unwrap(), before);
}

#[test]
fn render_read_only() {
    let Some(out) = render_dir() else { return };
    let save = |app: &mut WorkspaceApp, out: &Path, name: &str| {
        app.render().unwrap().save(out.join(format!("read-only-{name}.png"))).unwrap();
    };
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let (_fx, _db, mut app) = shop_in(true, theme, 2.0, egui::vec2(1280.0, 800.0));
        open(&mut app, "plans");
        app.event(ottosql::menu::key_press(Command::AddRow.shortcut().unwrap()));
        app.run_ok();
        save(&mut app, &out, &format!("data-{name}"));
        to_structure(&mut app);
        save(&mut app, &out, &format!("structure-{name}"));
        app.get_by_role_and_label(Role::ListBoxOption, "plans").click_secondary();
        app.run_ok();
        save(&mut app, &out, &format!("menu-{name}"));
        let (_fx, _db, mut app) = shop_in(true, theme, 2.0, egui::vec2(760.0, 500.0));
        save(&mut app, &out, &format!("narrow-{name}"));
    }
}
