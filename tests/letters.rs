//! egui draws its letters into one picture and starts a new one when the fonts change, among
//! other times. A text laid out before and kept points at letters that aren't there any more:
//! until 2026-12-27 the SQL on screen turned into scrambled letters when another interface font
//! was picked. Nothing the window draws may do that, whatever keeps it.

mod common;

use common::*;
use egui::{Event, Key, Modifiers, Role, Shape, Theme, ThemePreference};
use egui_kittest::kittest::Queryable;
use ottosql::model::Driver;
use ottosql::settings::InterfaceText;

/// Every text drawn is as it would be laid out now, and `sql` is among them.
fn letters_are_todays(app: &WorkspaceApp, sql: &str, when: &str) {
    fn texts(shape: &Shape, found: &mut Vec<std::sync::Arc<egui::Galley>>) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|s| texts(s, found)),
            Shape::Text(t) => found.push(t.galley.clone()),
            _ => {}
        }
    }
    // Where each letter goes and where in the picture it's taken from; one fading in has a
    // colour of its own.
    let letters = |g: &egui::Galley| -> Vec<_> {
        g.rows.iter().flat_map(|r| r.visuals.mesh.vertices.iter().map(|v| (v.pos, v.uv))).collect()
    };
    let mut drawn = Vec::new();
    app.output().shapes.iter().for_each(|clipped| texts(&clipped.shape, &mut drawn));
    assert!(drawn.iter().any(|g| g.text().contains(sql)), "{sql:?} isn't drawn {when}");
    for galley in drawn {
        let now = app.ctx.fonts_mut(|f| f.layout_job((*galley.job).clone()));
        assert!(
            letters(&galley) == letters(&now),
            "{:?} is drawn with letters that have gone, {when}",
            galley.text()
        );
    }
}

/// What's on screen now, after each thing that makes egui draw its letters anew.
fn check(app: &mut WorkspaceApp, sql: &str, place: &str) {
    letters_are_todays(app, sql, &format!("in {place}"));
    for font in ["IBM Plex Sans", "Inter"] {
        let interface = InterfaceText { font: font.into(), ..Default::default() };
        ottosql::fonts::apply(&app.ctx.clone(), &interface, &Default::default(), &Default::default());
        app.run_ok();
        letters_are_todays(app, sql, &format!("in {place}, with {font}"));
    }
    for theme in [ThemePreference::Dark, ThemePreference::Light] {
        app.ctx.set_theme(theme);
        app.run_ok();
        letters_are_todays(app, sql, &format!("in {place}, {theme:?}"));
    }
}

fn shop() -> (Fixture, WorkspaceApp) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("shop.duckdb");
    duckdb_file(
        &db,
        "CREATE TABLE plans (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         INSERT INTO plans VALUES (1, 'Free'), (2, 'Team');
         CREATE MACRO doubled(amount) AS amount * 2;",
    );
    let config = file_connection(Driver::Duckdb, "shop", &db);
    let mut app = workspace_with(config, None, Theme::Light, 1.0, egui::vec2(1280.0, 800.0));
    let listed =
        |a: &WorkspaceApp, name: &str| a.query_by_role_and_label(Role::ListBoxOption, name).is_some();
    wait_until(&mut app, "the lists", |a| listed(a, "plans") && listed(a, "doubled"));
    (fx, app)
}

fn wait_drawn(app: &mut WorkspaceApp, text: &str) {
    wait_until(app, text, |a| painted(a).iter().any(|(t, ..)| t.contains(text)));
}

#[test]
fn a_table_s_rows_and_its_ddl_keep_their_letters() {
    let (_fx, mut app) = shop();
    double_click(&mut app, Role::ListBoxOption, "plans");
    wait_for_structure(&mut app);
    wait_drawn(&mut app, "Team");
    check(&mut app, "Team", "the rows");
    app.get_by_role_and_label(Role::RadioButton, "Structure").click();
    wait_drawn(&mut app, "CREATE TABLE");
    check(&mut app, "CREATE TABLE", "the DDL");
}

#[test]
fn a_function_s_definition_keeps_its_letters() {
    let (_fx, mut app) = shop();
    double_click(&mut app, Role::ListBoxOption, "doubled");
    wait_drawn(&mut app, "CREATE OR REPLACE MACRO");
    check(&mut app, "CREATE OR REPLACE MACRO", "a macro's definition");
}

#[test]
fn a_query_and_its_history_keep_their_letters() {
    let (_fx, mut app) = shop();
    app.key_press_modifiers(Modifiers::COMMAND, Key::T);
    app.run_ok();
    app.event(Event::Paste("select name\nfrom plans".into()));
    app.run_ok();
    app.key_press(Key::Escape);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    wait_for(&mut app, "2 rows · ");
    check(&mut app, "select name\nfrom plans", "a query tab");

    let history = ottosql::workspace::HISTORY;
    app.key_press_modifiers(history.modifiers, history.logical_key);
    app.run_ok();
    wait_drawn(&mut app, "select name\nfrom plans");
    check(&mut app, "select name\nfrom plans", "History");
}
