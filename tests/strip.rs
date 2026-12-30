//! The strip at the top of a table's tab: the Data | Structure | Relations
//! switch and the buttons at its right end keep clear of each other however
//! narrow it is, a small window with a wide tables list beside it included.

mod common;

use common::*;
use egui::{Key, Rect, Role, Theme, vec2};
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::menu::Command;
use ottosql::model::Environment;

/// The tables list as it opens, and how narrow and wide it can be dragged.
const LIST: f32 = 256.0;
const LISTS: [f32; 3] = [180.0, LIST, 420.0];
/// The smallest a window can be, and up.
const WINDOWS: [f32; 8] = [760.0, 790.0, 820.0, 850.0, 900.0, 960.0, 1020.0, 1280.0];

fn workspace(window: f32, list: f32, theme: Theme, scale: f32) -> (Fixture, WorkspaceApp) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("sample.sqlite3");
    sample_file(&db, 100);
    let mut app = workspace_sized(&db, theme, Environment::Local, scale, vec2(window, 480.0));
    wait_until(&mut app, "the tables list", |a| {
        a.query_by_role_and_label(Role::ListBoxOption, "customers").is_some()
    });
    if list != LIST {
        drag_sideways(&mut app, egui::pos2(LIST, 400.0), list - LIST);
    }
    (fx, app)
}

fn open_table(app: &mut WorkspaceApp, name: &str) {
    double_click(app, Role::ListBoxOption, name);
    wait_until(app, "its rows", |a| a.query_by_role_and_label(Role::Grid, name).is_some());
    app.run_ok();
}

fn show(app: &mut WorkspaceApp, view: &str) {
    app.get_by_role_and_label(Role::RadioButton, view).click();
    app.run_ok();
    match view {
        "Structure" => {
            wait_until(app, "Structure", |a| a.query_by_role_and_label(Role::RadioButton, "Tabs").is_some())
        }
        "Relations" => wait_until(app, "Relations", |a| {
            a.state().workspace.as_ref().unwrap().relations_shown().is_some()
        }),
        _ => {}
    }
}

/// Types a filter in the bar and runs it.
fn run_filter(app: &mut WorkspaceApp, text: &str) {
    app.get_by_role_and_label(Role::Button, "Where").click();
    app.run_ok();
    app.get_by_role_and_label(Role::TextInput, "WHERE").focus();
    app.run_ok();
    app.event(egui::Event::Text(text.to_owned()));
    app.key_press(Key::Enter);
    app.run_ok();
}

/// What's in the strip that answers, from left to right.
fn strip(app: &WorkspaceApp) -> Vec<(String, Rect)> {
    let row = app.get_by_role_and_label(Role::RadioButton, "Structure").rect().center().y;
    let edge = app.get_by_role_and_label(Role::RadioButton, "Data").rect().left();
    let mut found: Vec<_> = app
        .query_all_by_role(Role::Button)
        .chain(app.query_all_by_role(Role::RadioButton))
        .map(|n| (n.accesskit_node().label().unwrap_or_default(), n.rect()))
        .filter(|(_, r)| (r.center().y - row).abs() < 10.0 && r.left() >= edge)
        .collect();
    found.sort_by(|a, b| a.1.left().total_cmp(&b.1.left()));
    found
}

/// Nothing runs under what's next to it or out of the window, and there's a
/// gap after the switch. Returns how wide the switch is.
fn assert_clear(app: &WorkspaceApp, last_view: &str, window: f32, what: &str) -> f32 {
    let strip = strip(app);
    for pair in strip.windows(2) {
        let [(a, left), (b, right)] = pair else { unreachable!() };
        let gap = if a == last_view { 12.0 } else { 2.0 };
        assert!(right.left() - left.right() >= gap - 0.6, "{what}: {b} on {a}: {strip:?}");
    }
    let (_, last) = strip.last().unwrap();
    assert!(last.right() <= window - 11.0, "{what}: out of the window: {strip:?}");
    let end = strip.iter().find(|(l, _)| l == last_view).unwrap().1.right();
    end - strip[0].1.left()
}

fn labels(app: &WorkspaceApp) -> Vec<String> {
    strip(app).into_iter().map(|(l, _)| l).collect()
}

/// In every view, with a filter on and without, on a table and on a view; and
/// the switch is the same from one view to the next, so it doesn't move under
/// the pointer.
#[test]
fn the_switch_and_the_buttons_keep_clear_of_each_other_at_any_width() {
    for window in WINDOWS {
        for list in LISTS {
            let (_fx, mut app) = workspace(window, list, Theme::Light, 1.0);
            let at = |what: &str| format!("{what} at {window}, the list at {list}");
            open_table(&mut app, "customers");
            let left = app.get_by_role_and_label(Role::RadioButton, "Data").rect().left();
            assert!((left - list - 15.0).abs() < 10.0, "the list is {list} wide: {left}");
            let mut widths = vec![assert_clear(&app, "Relations", window, &at("Data"))];
            assert_eq!(labels(&app)[3..5], ["Where", "Insert"], "{}", at("Data"));
            for view in ["Structure", "Relations", "Data"] {
                show(&mut app, view);
                widths.push(assert_clear(&app, "Relations", window, &at(view)));
            }
            run_filter(&mut app, "id > 1 AND id < 90");
            wait_until(&mut app, "the filtered rows", |a| {
                a.query_all_by_label_contains("of 88").next().is_some()
            });
            widths.push(assert_clear(&app, "Relations", window, &at("a filter on")));
            assert!(widths.iter().all(|w| (w - widths[0]).abs() < 0.6), "{}: {widths:?}", at("one switch"));

            open_table(&mut app, "scale_customers");
            let data = assert_clear(&app, "Structure", window, &at("a view"));
            show(&mut app, "Structure");
            let structure = assert_clear(&app, "Structure", window, &at("a view's structure"));
            assert!((data - structure).abs() < 0.6, "{}: {data} {structure}", at("a view"));

            let ctx = app.ctx.clone();
            app.state_mut().workspace.as_mut().unwrap().menu_command(Command::NewTable, &ctx);
            app.run_ok();
            assert_clear(&app, "Relations", window, &at("a new table"));
        }
    }
}

/// The words drawn in the strip, of its switch and its buttons, from left to right.
fn words(app: &WorkspaceApp) -> Vec<String> {
    let strip = strip(app);
    let mut words: Vec<_> = painted(app)
        .into_iter()
        .filter(|(text, _, at)| !text.is_empty() && strip.iter().any(|(_, r)| r.contains(at.center())))
        .map(|(text, _, at)| (at.left(), text))
        .collect();
    words.sort_by(|a, b| a.0.total_cmp(&b.0));
    words.into_iter().map(|(_, text)| text).collect()
}

/// With room for it all, icons and words; then the switch's icons go, then the
/// buttons' words, then the switch's words. What's an icon alone still has its
/// name for a screen reader, and says it on hover.
#[test]
fn the_strip_gives_up_its_icons_then_its_words_as_it_narrows() {
    let all = ["Data", "Structure", "Relations", "Where", "Insert"];
    let mut switch = Vec::new();
    for (window, list, drawn) in
        [(1280.0, LIST, &all[..]), (760.0, LIST, &all[..]), (850.0, 420.0, &all[..3]), (760.0, 420.0, &[])]
    {
        let (_fx, mut app) = workspace(window, list, Theme::Light, 1.0);
        open_table(&mut app, "customers");
        assert_eq!(words(&app), drawn, "at {window}, the list at {list}");
        assert_eq!(labels(&app)[..5], all, "at {window}, the list at {list}");
        switch.push(assert_clear(&app, "Relations", window, "the switch"));

        app.get_by_role_and_label(Role::RadioButton, "Structure").hover();
        app.run_ok();
        let said = app.query_all_by_label("Structure").count();
        assert_eq!(said > 1, drawn.is_empty(), "a word on hover only where it isn't drawn: {said}");
    }
    assert!(switch[1] < switch[0] - 50.0, "without its icons: {switch:?}");
    assert!((switch[1] - switch[2]).abs() < 0.6 && switch[3] < switch[2] - 80.0, "{switch:?}");
}

/// Each step of it, for looking at.
#[test]
fn render_the_strip() {
    let Some(out) = render_dir() else { return };
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        for (step, window, list) in [("full", 900.0, LIST), ("words", 760.0, LIST), ("icons", 760.0, 420.0)] {
            let (_fx, mut app) = workspace(window, list, theme, 2.0);
            open_table(&mut app, "customers");
            run_filter(&mut app, "id > 1 AND id < 90");
            wait_until(&mut app, "the filtered rows", |a| {
                a.query_all_by_label_contains("of 88").next().is_some()
            });
            app.event(egui::Event::PointerMoved(egui::pos2(0.0, 0.0)));
            app.run_ok();
            app.render().unwrap().save(out.join(format!("strip-room-{step}-{name}.png"))).unwrap();
        }
    }
}
