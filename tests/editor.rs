//! The SQL editor on its own, driven headlessly.
//!
//! The spike's pass mark for the editor is checked here: typing into a
//! 1,000-line script stays within a frame. Run with `--nocapture` (and
//! `--release` for optimised numbers) to see the timings.

use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{Event, Galley, Key, Modifiers, Role, Shape, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::editor::{Link, Routine, Run, SchemaIndex, SqlEditor, Target, sql::Dialect};
use ottosql::settings::InterfaceText;
use ottosql::theme::Palette;

struct EditorApp {
    editor: SqlEditor,
    schema: SchemaIndex,
    /// The SQL each ⌘↩ asked to run.
    runs: Vec<String>,
    /// The tables whose columns it asked for since the tables were last read.
    asked: Vec<String>,
    /// Another tab is in front: the editor isn't drawn.
    behind: bool,
}

fn editor_app(text: &str, dialect: Dialect) -> Harness<'static, EditorApp> {
    let mut schema = SchemaIndex::new(vec!["customers".into(), "orders".into(), "plans".into()]);
    schema.set_columns("customers", vec![("id".into(), "integer".into()), ("email".into(), "text".into())]);
    schema.set_columns("orders", vec![("id".into(), "integer".into()), ("total".into(), "numeric".into())]);
    let state = EditorApp {
        editor: SqlEditor::new(egui::Id::unique("editor"), text, dialect),
        schema,
        runs: Vec::new(),
        asked: Vec::new(),
        behind: false,
    };
    let mut app = Harness::builder()
        .with_size(vec2(900.0, 600.0))
        .with_context_setup(ottosql::theme::install)
        .build_ui_state(
            |ui, s: &mut EditorApp| {
                if s.behind {
                    return;
                }
                let p = Palette::of(ui.ctx());
                let out = s.editor.show(ui, &p, &s.schema);
                s.asked.extend(out.needs.tables);
                if out.run == Some(Run::Current) {
                    let (Target::Selection(range) | Target::Statement(range)) = s.editor.target(ui.ctx());
                    s.runs.push(s.editor.text[range].to_owned());
                }
            },
            state,
        );
    app.run_ok();
    app
}

/// Focuses the editor with the cursor at a byte offset.
fn focus_at(app: &mut Harness<'static, EditorApp>, byte: usize) {
    app.state_mut().editor.place_cursor(byte);
    app.run_ok();
}

fn type_text(app: &mut Harness<'static, EditorApp>, text: &str) {
    for ch in text.chars() {
        app.event(Event::Text(ch.to_string()));
        app.run_ok();
    }
}

/// Types `text`, or presses ↩ for a new line, which egui doesn't take as text.
fn type_or_enter(app: &mut Harness<'static, EditorApp>, text: &str) {
    if text == "\n" { app.key_press(Key::Enter) } else { app.event(Event::Text(text.to_owned())) }
}

fn script(lines: usize) -> String {
    (0..lines)
        .map(|i| format!("select id, email, 'row {i}' as label from customers where id = {i}; -- line {i}\n"))
        .collect()
}

/// Mean time per keystroke, and per cursor move, in a script of `lines` lines. A frame passes
/// between two keys, as in the app: letting go of a key draws one, and so does the cursor's
/// blink. Without it, egui still had every line it laid out for the key before, and a key took
/// an eighth of what it did for anyone typing (until 2026-12-27).
fn typing_cost(lines: usize) -> (Duration, Duration) {
    let text = script(lines);
    let mut app = editor_app(&text, Dialect::Postgres);
    focus_at(&mut app, text.len() / 2);
    let mean = |v: Vec<Duration>| v.iter().sum::<Duration>() / v.len() as u32;
    let mut typing = Vec::new();
    for ch in "and email like '%@example.com' ".chars() {
        app.step();
        app.event(Event::Text(ch.to_string()));
        let started = Instant::now();
        app.step();
        typing.push(started.elapsed());
    }
    let mut moving = Vec::new();
    for _ in 0..20 {
        app.step();
        app.key_press(Key::ArrowDown);
        let started = Instant::now();
        app.step();
        moving.push(started.elapsed());
    }
    assert!(app.state().editor.text.contains("and email like '%@example.com' "));
    (mean(typing), mean(moving))
}

/// A key lays out only the lines it changed, so typing stays within a frame up to about a
/// thousand lines. The rest of what a key costs still grows with the script (REQUIREMENTS.md
/// QRY-9); the 10,000-line figure is reported, not asserted.
#[test]
fn typing_stays_within_a_frame_up_to_a_thousand_lines() {
    for lines in [1_000, 10_000] {
        let (typing, moving) = typing_cost(lines);
        eprintln!("{lines} lines: typing {typing:?} per key, moving {moving:?} per key");
        if lines == 1_000 {
            // Optimised builds; debug builds run several times slower.
            let budget = if cfg!(debug_assertions) { 120 } else { 16 };
            assert!(typing < Duration::from_millis(budget), "typing {typing:?} at {lines} lines");
        }
    }
}

/// The editor's text as it was last drawn.
fn laid_out(app: &Harness<'static, EditorApp>) -> Arc<Galley> {
    fn walk(shape: &Shape, text: &str, found: &mut Option<Arc<Galley>>) {
        match shape {
            Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, text, found)),
            Shape::Text(t) if t.galley.text() == text => *found = Some(t.galley.clone()),
            _ => {}
        }
    }
    let mut found = None;
    let text = &app.state().editor.text;
    app.output().shapes.iter().for_each(|clipped| walk(&clipped.shape, text, &mut found));
    found.expect("the editor's text is drawn")
}

/// The editor's text as egui lays it out by itself, with nothing kept from before.
fn afresh(app: &Harness<'static, EditorApp>) -> Arc<Galley> {
    let ctx = &app.ctx;
    let font = ottosql::fonts::look(ctx).editor.clone();
    let job =
        ottosql::editor::highlight(&app.state().editor.text, &Palette::of(ctx), Dialect::Postgres, &font);
    ctx.fonts_mut(|f| f.layout_job(job))
}

/// A key lays out only the line it's typed in: every other line is the very one that was laid
/// out before, however many frames were drawn in between. Until 2026-12-27 a frame between two
/// keys was enough to lay the whole script out again: 34 ms a key at 1,000 lines, not 2.
#[test]
fn a_key_lays_out_only_the_line_it_s_typed_in() {
    let text = script(300);
    let mut app = editor_app(&text, Dialect::Postgres);
    focus_at(&mut app, text.find("customers where id = 150").unwrap());
    for typed in ["x", "\n", "y", "'z'"] {
        let before = laid_out(&app);
        for _ in 0..3 {
            app.step();
        }
        type_or_enter(&mut app, typed);
        app.step();
        let after = laid_out(&app);
        assert_ne!(before.text(), after.text());
        let known: Vec<_> = before.rows.iter().map(|r| Arc::as_ptr(&r.row)).collect();
        let new = after.rows.iter().filter(|r| !known.contains(&Arc::as_ptr(&r.row))).count();
        assert!((1..=2).contains(&new), "{typed:?} laid out {new} of {} lines", after.rows.len());
    }
}

/// A query tab come back to is drawn as it was, not laid out again.
#[test]
fn a_tab_come_back_to_is_still_laid_out() {
    let mut app = editor_app(&script(50), Dialect::Postgres);
    let before = laid_out(&app);
    app.state_mut().behind = true;
    for _ in 0..5 {
        app.step();
    }
    app.state_mut().behind = false;
    app.step();
    assert!(Arc::ptr_eq(&before, &laid_out(&app)));
}

/// Lines kept from before are put together into just what egui makes of the whole text, whatever
/// is typed, pasted, taken out or put back.
#[test]
fn lines_kept_from_before_are_laid_out_as_the_whole_text_is() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    let same = |app: &Harness<'static, EditorApp>, what: &str| {
        let (drawn, afresh) = (laid_out(app), afresh(app));
        assert_eq!(*drawn, *afresh, "after {what}: {:?}", app.state().editor.text);
    };
    for paste in [
        "select 1",
        "\n",
        "\n\n",
        "select 'a string\nover two lines', 2;\n",
        "/* a comment\n\nover three */\nselect \"naïve\" -- → ✓\n",
        "\tselect\t1;  \n  \n",
        "select $$ a body\n  with 'quotes' $$;\r\n",
    ] {
        app.event(Event::Paste(paste.to_owned()));
        app.run_ok();
        same(&app, "a paste");
    }
    // A quote or a comment that opens changes how everything after it is coloured, and closing
    // it changes it back.
    for at in [0, 9, 40] {
        focus_at(&mut app, at);
        for ch in ["'", "x", "'", "\n", "/", "*", "*", "/", "-", "-"] {
            type_or_enter(&mut app, ch);
            app.run_ok();
            same(&app, ch);
        }
        for _ in 0..4 {
            app.key_press(Key::Backspace);
            app.run_ok();
            same(&app, "Backspace");
        }
    }
    for _ in 0..6 {
        app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
        app.run_ok();
        same(&app, "an undo");
    }
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.key_press(Key::Backspace);
    app.run_ok();
    assert_eq!(app.state().editor.text, "");
    app.event(Event::Text("select 2".into()));
    app.run_ok();
    same(&app, "taking it all out");
}

/// egui draws its letters into one picture and starts a new one when the fonts change, among
/// other times. What was laid out before points at the old one, so it's laid out again.
#[test]
fn the_text_is_laid_out_again_when_the_letters_are_drawn_anew() {
    let mut app = editor_app(&script(20), Dialect::Postgres);
    focus_at(&mut app, 0);
    let fresh = |app: &mut Harness<'static, EditorApp>, what: &str| {
        app.run_ok();
        assert_eq!(*laid_out(app), *afresh(app), "after {what}");
    };
    // Letters go into the picture in the order they're first needed: other ones first now.
    let interface = InterfaceText { font: "IBM Plex Sans".into(), ..Default::default() };
    ottosql::fonts::apply(&app.ctx, &interface, &Default::default(), &Default::default());
    fresh(&mut app, "another interface font");
    app.event(Event::Text("x".into()));
    fresh(&mut app, "a key in it");
    app.ctx.set_theme(egui::ThemePreference::Dark);
    fresh(&mut app, "the dark theme");
    app.ctx.set_theme(egui::ThemePreference::Light);
    fresh(&mut app, "the light theme");
    app.set_pixels_per_point(2.0);
    fresh(&mut app, "a sharper screen");
    app.event(Event::Text("y".into()));
    fresh(&mut app, "a key on it");
}

#[test]
fn run_takes_the_statement_under_the_cursor() {
    let text = "select 1;\nselect 'a;b' as x;\nselect 3";
    let mut app = editor_app(text, Dialect::Postgres);
    focus_at(&mut app, text.find("'a;b'").unwrap());
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    app.run_ok();
    assert_eq!(app.state().runs, ["select 'a;b' as x"]);
}

#[test]
fn autocomplete_offers_tables_and_columns_and_tab_accepts() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from cu");
    assert!(app.query_by_role_and_label(Role::ListBoxOption, "customers").is_some());
    app.key_press(Key::Tab);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from customers");

    type_text(&mut app, " c where c.em");
    assert!(app.query_by_role_and_label(Role::ListBoxOption, "email").is_some());
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from customers c where c.email");
    assert!(!app.state().editor.is_offering());
}

fn offered(app: &Harness<'static, EditorApp>) -> Vec<String> {
    app.query_all_by_role(Role::ListBoxOption).filter_map(|n| n.accesskit_node().label()).collect()
}

fn ctrl_space(app: &mut Harness<'static, EditorApp>) {
    app.key_press_modifiers(Modifiers::CTRL, Key::Space);
    app.run_ok();
}

/// The editor on tables whose names and columns begin as SQL's own words do.
fn lookalikes() -> Harness<'static, EditorApp> {
    let mut app = editor_app("", Dialect::Postgres);
    let tables = ["orders", "order_items", "settings", "online_orders", "customers"];
    app.state_mut().schema = SchemaIndex::new(tables.map(str::to_owned).to_vec());
    let columns = [
        "id",
        "id_type",
        "description",
        "ascii_name",
        "order_id",
        "end_date",
        "is_active",
        "invoice",
        "total",
        "total_due",
        "nullable",
        "from_date",
        "amount",
        "amount_due",
        "deleted_at",
    ];
    app.state_mut().schema.set_columns("orders", columns.map(|c| (c.to_owned(), "text".to_owned())).to_vec());
    focus_at(&mut app, 0);
    app
}

/// What the editor has once `typed` is typed and Enter pressed.
fn entered(typed: &str) -> String {
    let mut app = lookalikes();
    type_text(&mut app, typed);
    app.key_press(Key::Enter);
    app.run_ok();
    app.state().editor.text.clone()
}

/// A word that's whole is left as it is, and Enter is a new line, whatever longer names begin
/// with it (until 27 Dec 2026 `desc` became `description`; ISSUES-OTHERS.md, 13).
#[test]
fn enter_after_a_whole_word_is_a_new_line() {
    let wrong: Vec<String> = [
        // SQL's own words, where they can stand.
        "select * from orders order by id desc",
        "select * from orders order by id asc",
        "select * from orders order by id DESC",
        "select * from orders where total = 1 or",
        "select * from orders where total is null",
        "select * from orders where total not in",
        "select case when id = 1 then 2 end",
        "select id from",
        "select * from orders where id = 1 order",
        "select * from orders where id in (select id from orders) or",
        "update orders set",
        "select * from orders o join customers on",
        "insert into orders (id) values (1) on conflict (id) do update set",
        // Names that are whole.
        "select * from orders order by id",
        "select total from orders order by total",
        "select * from orders o where o.id",
        "select * from orders order by ID",
        // Names being given.
        "select * from orders o",
        "select * from orders us",
        "select * from orders gr",
        "select * from orders as o",
        "select * from orders join customers c",
        "select * from (select id from orders where id = 1) o",
        "update orders o",
        "select total as amount",
    ]
    .into_iter()
    .filter(|typed| entered(typed) != format!("{typed}\n"))
    .map(|typed| format!("{typed}⏎ gave {}", entered(typed)))
    .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Where a word can't be SQL's own, or isn't whole, the list's first is still what Enter takes.
#[test]
fn enter_still_takes_what_a_word_begins() {
    for (typed, gives) in [
        ("select * from order", "select * from orders"),
        ("select * from orders where order", "select * from orders where order_id"),
        ("select * from orders where is", "select * from orders where is_active"),
        ("select * from orders order by desc", "select * from orders order by description"),
        ("select * from orders where id = 1 and end", "select * from orders where id = 1 and end_date"),
        ("select * from orders where o", "select * from orders where order_id"),
        ("select * from orders where am", "select * from orders where amount"),
        ("select * from orders where lower", "select * from orders where lower()"),
        ("select * from orders, cu", "select * from orders, customers"),
        ("update set", "update settings"),
    ] {
        assert_eq!(entered(typed), gives, "{typed}");
    }
}

/// Right after a table, what's typed may be its alias: `where` and the rest are in the list with
/// none of them chosen, so Enter is a new line, and Tab or the arrows take one.
#[test]
fn a_word_right_after_a_table_is_only_taken_when_it_s_asked_for() {
    let chosen = |app: &Harness<'static, EditorApp>| {
        let mut all = app.query_all_by_role(Role::ListBoxOption);
        all.any(|n| n.accesskit_node().toggled() == Some(egui::accesskit::Toggled::True))
    };
    for (typed, first, second) in [
        ("select * from orders w", "where", "window"),
        ("select * from orders wh", "where", "where"),
        ("SELECT * FROM orders O", "ORDER", "OFFSET"),
        ("select * from orders or", "order", "order"),
        ("select * from orders join customers o", "on", "order"),
        ("update orders s", "set", "set"),
        ("delete from orders w", "where", "where"),
    ] {
        let table = &typed[..typed.rfind(' ').unwrap()];
        for asked in [false, true] {
            let pressed = |keys: &[Key]| {
                let mut app = lookalikes();
                type_text(&mut app, typed);
                if asked {
                    ctrl_space(&mut app);
                }
                assert_eq!(offered(&app)[0], first, "{typed}");
                assert!(!chosen(&app), "{typed}");
                for key in keys {
                    app.key_press(*key);
                    app.run_ok();
                }
                app.state().editor.text.clone()
            };
            assert_eq!(pressed(&[Key::Enter]), format!("{typed}\n"));
            assert_eq!(pressed(&[Key::Tab]), format!("{table} {first}"));
            assert_eq!(pressed(&[Key::ArrowDown, Key::Enter]), format!("{table} {first}"));
            assert_eq!(pressed(&[Key::ArrowDown, Key::ArrowDown, Key::Enter]), format!("{table} {second}"));
            assert_eq!(pressed(&[Key::Escape, Key::Enter]), format!("{typed}\n"));
        }
    }
    // One moved to stays the choice as more of it is typed.
    let mut app = lookalikes();
    type_text(&mut app, "select * from orders w");
    app.key_press(Key::ArrowDown);
    app.run_ok();
    type_text(&mut app, "h");
    assert!(chosen(&app));
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from orders where");
    // An alias typed and gone on from: the list goes with its word.
    let mut app = lookalikes();
    type_text(&mut app, "select * from orders o");
    assert!(app.state().editor.is_offering());
    type_text(&mut app, " ");
    assert!(!app.state().editor.is_offering());
    type_text(&mut app, "wh");
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from orders o where", "after the alias it's chosen");
}

/// Longer names are still in the list, under the whole word, and Tab leaves it too.
#[test]
fn a_whole_word_is_first_in_the_list() {
    let mut app = lookalikes();
    type_text(&mut app, "select * from orders order by id desc");
    assert_eq!(offered(&app)[..2], ["desc", "description"]);
    app.key_press(Key::Tab);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from orders order by id desc");
    assert!(!app.state().editor.is_offering());

    let mut app = lookalikes();
    type_text(&mut app, "select * from orders order by id desc");
    app.key_press(Key::ArrowDown);
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from orders order by id description");
}

/// Typed fast, or in a long script: the last letter and Enter come in the same frame, when the
/// list is still the one for the letters before it.
#[test]
fn enter_right_behind_a_letter_leaves_the_word() {
    for key in [Key::Enter, Key::Tab] {
        let mut app = lookalikes();
        let columns = ["totals", "total"].map(|c| (c.to_owned(), "text".to_owned()));
        app.state_mut().schema.set_columns("orders", columns.to_vec());
        type_text(&mut app, "select * from orders order by tota");
        assert_eq!(offered(&app)[0], "totals");
        // Straight into the frame's input: `event` gives each a frame of its own.
        let pressed =
            Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE };
        app.input_mut().events.extend([Event::Text("l".to_owned()), pressed]);
        app.run_ok();
        let text = &app.state().editor.text;
        assert_eq!(text.trim_end(), "select * from orders order by total", "{key:?}");
    }
}

/// Typed before a table's columns have come: nothing to show, and the list
/// opens once they arrive, with no second press (found 2026-11-14).
#[test]
fn columns_that_arrive_late_open_the_list() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from plans p where p.");
    assert!(!app.state().editor.is_offering(), "plans' columns aren't known yet");
    app.state_mut()
        .schema
        .set_columns("plans", vec![("seats".into(), "integer".into()), ("name".into(), "text".into())]);
    app.run_ok();
    assert_eq!(offered(&app), ["seats", "name"]);
}

fn function(schema: &str, name: &str, procedure: bool) -> Routine {
    let label = if schema == "public" { name.to_owned() } else { format!("{schema}.{name}") };
    Routine { label, schema: schema.into(), name: name.into(), procedure }
}

/// The database's own functions are read as it's connected to. One typed before they've come is
/// offered once they do (until 2027-01-01 it took another letter; found as a server was slow to
/// say what it has).
#[test]
fn functions_that_arrive_late_open_the_list() {
    let all = || {
        vec![
            function("public", "zzprice", false),
            function("billing", "zznet", false),
            function("billing", "zzclose", true),
        ]
    };
    for (typed, comes) in [
        ("select zzpr", "zzprice()"),
        ("select * from orders where zzpr", "zzprice()"),
        ("select billing.zz", "zznet()"),
        ("call zzclo", "billing.zzclose()"),
    ] {
        let mut app = editor_app("", Dialect::Postgres);
        let schemas = vec![("billing".into(), "invoices".into())];
        app.state_mut().schema = SchemaIndex::new(vec!["orders".into()]).with_schemas(schemas);
        app.state_mut().schema.suppose_columns(vec![("orders".into(), vec![("id".into(), "int".into())])]);
        app.state_mut().schema.set_columns("orders", vec![("id".into(), "int".into())]);
        focus_at(&mut app, 0);
        type_text(&mut app, typed);
        assert_eq!(offered(&app), [""; 0], "{typed}: they aren't read yet");
        // Something else that comes first doesn't end the wait.
        app.state_mut().schema.set_temporary(vec!["create temp table t (id int)".into()]);
        app.run_ok();
        assert_eq!(offered(&app), [""; 0], "{typed}");
        app.state_mut().schema.set_routines(all());
        app.run_ok();
        assert_eq!(offered(&app), [comes], "{typed}");
        app.key_press(Key::Enter);
        app.run_ok();
        let text = app.state().editor.text.clone();
        assert!(text.ends_with(comes) && !app.state().editor.is_offering(), "{text}");
    }
}

/// The same of the tables, which are read then too, in whichever order the two lists come.
#[test]
fn tables_that_arrive_late_open_the_list() {
    let tables = |app: &mut Harness<'static, EditorApp>| {
        let names = vec!["orders".into(), "billing.invoices".into()];
        let named = vec![("public".into(), "orders".into()), ("billing".into(), "invoices".into())];
        app.state_mut().schema.replace_tables(names, named);
        app.run_ok();
    };
    let functions = |app: &mut Harness<'static, EditorApp>| {
        app.state_mut().schema.set_routines(vec![function("billing", "zznet", false)]);
        app.run_ok();
    };
    for (typed, comes) in [
        ("select * from ord", vec!["orders"]),
        ("select * from ", vec!["orders", "billing.invoices"]),
        ("update ord", vec!["orders"]),
        ("select * from billing.inv", vec!["invoices"]),
        ("select * from orders wh", vec!["where"]),
        // A schema's own function: it takes both to know it.
        ("select billing.zz", vec!["zznet()"]),
        ("select yyy", vec![]),
    ] {
        for tables_first in [true, false] {
            let mut app = editor_app("", Dialect::Postgres);
            app.state_mut().schema = SchemaIndex::default();
            focus_at(&mut app, 0);
            type_text(&mut app, typed);
            assert_eq!(offered(&app), [""; 0], "{typed}: nothing's read yet");
            if tables_first {
                tables(&mut app);
                functions(&mut app);
            } else {
                functions(&mut app);
                tables(&mut app);
            }
            assert_eq!(offered(&app), comes, "{typed}, tables first: {tables_first}");
        }
    }
}

/// A table typed before the list of them has come: its columns are asked for once it has, and
/// offered once they've come too.
#[test]
fn columns_of_a_table_that_arrives_late_open_the_list() {
    let mut app = editor_app("", Dialect::Postgres);
    app.state_mut().schema = SchemaIndex::default();
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from orders o where o.");
    assert!(app.state().asked.is_empty(), "nothing says it's a table");
    app.state_mut().schema.replace_tables(vec!["orders".into()], Vec::new());
    app.run_ok();
    assert_eq!(app.state().asked, ["orders"]);
    assert!(!app.state().editor.is_offering());
    app.state_mut().schema.set_columns("orders", vec![("total".into(), "numeric".into())]);
    app.run_ok();
    assert_eq!(offered(&app), ["total"]);
}

/// What comes late opens a list for the word it was typed in, and over no other: not where the
/// cursor went since, nor once the query's run.
#[test]
fn what_arrives_late_opens_no_list_elsewhere() {
    let all = |schema: &mut SchemaIndex| {
        schema.replace_tables(vec!["orders".into()], Vec::new());
        schema.set_routines(vec![function("public", "zzprice", false)]);
        schema.set_columns("orders", vec![("id".into(), "int".into()), ("zzsum".into(), "int".into())]);
    };
    let text = "sel id from orders where zz";
    let open = ["zzsum", "zzprice()"];
    type Since = fn(&mut Harness<'static, EditorApp>);
    let since: [(&str, Since, &[&str]); 7] = [
        ("nothing", |_| (), &open),
        (
            "left and back in the word",
            |app| {
                app.key_press(Key::ArrowLeft);
                app.run_ok();
                app.key_press(Key::ArrowRight);
            },
            &open,
        ),
        (
            "out of the word, and back",
            |app| {
                app.key_press_modifiers(Modifiers::ALT, Key::ArrowLeft);
                app.run_ok();
                app.key_press(Key::ArrowLeft);
                app.run_ok();
                app.key_press(Key::ArrowRight);
                app.run_ok();
                app.key_press_modifiers(Modifiers::ALT, Key::ArrowRight);
            },
            &[],
        ),
        ("into a word that has more", |app| app.state_mut().editor.place_cursor(3), &[]),
        ("run", |app| app.key_press_modifiers(Modifiers::COMMAND, Key::Enter), &[]),
        ("a new line", |app| app.key_press(Key::Enter), &[]),
        (
            "rewritten",
            |app| {
                let (ctx, end) = (app.ctx.clone(), app.state().editor.text.len());
                app.state_mut().editor.replace(&ctx, end - 2..end, "zz");
            },
            &[],
        ),
    ];
    for (what, since, comes) in since {
        let mut app = editor_app("", Dialect::Postgres);
        app.state_mut().schema = SchemaIndex::default();
        focus_at(&mut app, 0);
        type_text(&mut app, text);
        assert_eq!(offered(&app), [""; 0], "{what}");
        since(&mut app);
        app.run_ok();
        all(&mut app.state_mut().schema);
        app.run_ok();
        assert_eq!(offered(&app), comes, "{what}");
    }
}

/// They come, and there's nothing of them to offer: no list opens over what's being written.
#[test]
fn functions_that_arrive_late_open_nothing_they_aren_t_in() {
    for typed in ["select zzpr ", "select zzpr, ", "select * from zzpr", "select yyy", "select 'zzpr", ""] {
        for come in [vec![function("public", "zzprice", false)], Vec::new()] {
            let mut app = editor_app("", Dialect::Postgres);
            focus_at(&mut app, 0);
            type_text(&mut app, typed);
            app.key_press(Key::Escape);
            app.run_ok();
            app.state_mut().schema.set_routines(come);
            app.run_ok();
            assert_eq!(offered(&app), [""; 0], "{typed:?}");
            assert_eq!(app.state().editor.text, typed);
        }
    }
}

#[test]
fn ctrl_space_waits_for_columns_too() {
    let text = "select  from plans";
    let mut app = editor_app(text, Dialect::Postgres);
    focus_at(&mut app, "select ".len());
    ctrl_space(&mut app);
    // Tables only, for now: plans' columns are on their way.
    assert!(offered(&app).contains(&"plans".to_owned()));
    app.key_press(Key::Escape);
    app.run_ok();
    ctrl_space(&mut app);
    app.state_mut().schema.set_columns("plans", vec![("seats".into(), "integer".into())]);
    app.run_ok();
    assert_eq!(offered(&app).first().map(String::as_str), Some("seats"));
}

/// Ctrl+Space before anything's typed: the list stays open (it closed on the
/// next frame until 2026-12-12), and closes once the cursor leaves its word.
#[test]
fn ctrl_space_s_list_stays_until_the_cursor_leaves_its_word() {
    let text = "select * from  where true";
    let mut app = editor_app(text, Dialect::Postgres);
    focus_at(&mut app, "select * from ".len());
    ctrl_space(&mut app);
    for _ in 0..3 {
        app.run_ok();
    }
    assert_eq!(offered(&app), ["customers", "orders", "plans"]);
    // Narrowed by typing, as any list is.
    type_text(&mut app, "o");
    assert_eq!(offered(&app), ["orders"]);
    // Out of its word: closed.
    app.key_press(Key::End);
    app.run_ok();
    assert!(!app.state().editor.is_offering());
}

/// A choice made inside a word replaces all of it, not just what's before the cursor.
#[test]
fn a_choice_inside_a_word_replaces_all_of_it() {
    let text = "select * from ordrs";
    let mut app = editor_app(text, Dialect::Postgres);
    focus_at(&mut app, "select * from or".len());
    ctrl_space(&mut app);
    assert_eq!(offered(&app), ["orders"]);
    app.key_press(Key::Tab);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from orders");
}

/// A function goes in with its brackets, the cursor between them.
#[test]
fn a_function_puts_the_cursor_in_its_brackets() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    type_text(&mut app, "select cou");
    assert_eq!(offered(&app).first().map(String::as_str), Some("count()"));
    app.key_press(Key::Tab);
    app.run_ok();
    type_text(&mut app, "*");
    assert_eq!(app.state().editor.text, "select count(*)");
}

/// After JOIN, the tables a foreign key links with come first, with their ON clause.
#[test]
fn join_offers_the_linked_table_with_its_on_clause() {
    let mut app = editor_app("", Dialect::Postgres);
    app.state_mut().schema.add_links(vec![Link {
        from: "orders".into(),
        from_columns: vec!["customer_id".into()],
        to: "customers".into(),
        to_columns: vec!["id".into()],
    }]);
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from orders o join ");
    ctrl_space(&mut app);
    let join = "customers c ON c.id = o.customer_id";
    assert_eq!(offered(&app).first().map(String::as_str), Some(join));
    // The list is wide enough for it.
    let row = app.get_by_role_and_label(Role::ListBoxOption, join).rect();
    assert!(row.width() > 320.0, "{row:?}");
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, format!("select * from orders o join {join}"));
}

fn orders_to_customers() -> Link {
    Link {
        from: "orders".into(),
        from_columns: vec!["customer_id".into()],
        to: "customers".into(),
        to_columns: vec!["id".into()],
    }
}

/// Keys that come while the list is open go on top, and are the choice:
/// Enter took the plain table that was on top before them (a slow
/// connection's race, found 2026-12-14).
#[test]
fn keys_that_arrive_late_are_the_choice() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from orders o join ");
    ctrl_space(&mut app);
    assert_eq!(offered(&app), ["customers", "orders", "plans"]);
    app.state_mut().schema.add_links(vec![orders_to_customers()]);
    app.run_ok();
    let join = "customers c ON c.id = o.customer_id";
    assert_eq!(offered(&app).first().map(String::as_str), Some(join));
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, format!("select * from orders o join {join}"));
}

/// The tables read again, their columns gone until they're fetched again.
fn read_tables_again(app: &mut Harness<'static, EditorApp>) {
    let tables = ["customers", "orders", "plans"].map(str::to_owned).to_vec();
    app.state_mut().schema.replace_tables(tables, Vec::new());
    app.state_mut().asked.clear();
}

/// Once they're asked for.
fn plans_columns_come(app: &mut Harness<'static, EditorApp>) {
    assert!(app.state().asked.contains(&"plans".to_owned()), "never asked for");
    app.state_mut().schema.set_columns("plans", vec![("price".into(), "numeric".into())]);
}

/// The columns asked for came, and the tables were read again before they were seen: nothing
/// was offered however long one waited (a slow list of functions did it, found 2026-12-27).
#[test]
fn columns_lost_before_they_re_seen_are_waited_for_again() {
    let mut app = editor_app("", Dialect::Postgres);
    // Nothing fetched yet, as on a new connection.
    let tables = ["customers", "orders", "plans"].map(str::to_owned).to_vec();
    app.state_mut().schema = SchemaIndex::new(tables);
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from plans p where p.");
    assert!(offered(&app).is_empty(), "not known yet");
    plans_columns_come(&mut app);
    read_tables_again(&mut app);
    app.run_ok();
    assert!(offered(&app).is_empty());
    plans_columns_come(&mut app);
    app.run_ok();
    assert_eq!(offered(&app), ["price"]);
}

/// Columns on offer come back once they're fetched again.
#[test]
fn columns_on_offer_come_back_after_the_tables_are_read_again() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from plans p where p.");
    plans_columns_come(&mut app);
    app.run_ok();
    assert_eq!(offered(&app), ["price"]);
    read_tables_again(&mut app);
    app.run_ok();
    plans_columns_come(&mut app);
    app.run_ok();
    assert_eq!(offered(&app), ["price"]);
    // Closed with Escape, they don't.
    app.key_press(Key::Escape);
    app.run_ok();
    read_tables_again(&mut app);
    app.run_ok();
    assert!(app.state().asked.is_empty());
    assert!(!app.state().editor.is_offering());
}

/// One moved to with the arrows stays the choice as the list changes around it.
#[test]
fn a_choice_made_with_the_arrows_stays_as_the_list_changes() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from orders o join ");
    ctrl_space(&mut app);
    for _ in 0..2 {
        app.key_press(Key::ArrowDown);
        app.run_ok();
    }
    app.state_mut().schema.add_links(vec![orders_to_customers()]);
    app.run_ok();
    assert_eq!(offered(&app).len(), 4, "the join came");
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from orders o join plans");
}

#[test]
fn insert_offers_its_table_s_columns() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    type_text(&mut app, "insert into customers (id, em");
    assert_eq!(offered(&app), ["email"]);
    app.key_press(Key::Tab);
    app.run_ok();
    assert_eq!(app.state().editor.text, "insert into customers (id, email");
}

#[test]
fn a_schema_s_tables_after_its_name() {
    let mut app = editor_app("", Dialect::Postgres);
    app.state_mut().schema = SchemaIndex::new(vec!["customers".into(), "billing.invoices".into()])
        .with_schemas(vec![("public".into(), "customers".into()), ("billing".into(), "invoices".into())]);
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from billing.inv");
    assert_eq!(offered(&app), ["invoices"]);
    app.key_press(Key::Tab);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from billing.invoices");
}

#[test]
fn a_with_s_columns_by_its_name() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    type_text(&mut app, "with r as (select total from orders) select r.to");
    assert_eq!(offered(&app), ["total"]);
}

#[test]
fn escape_closes_the_offer_and_keeps_the_text() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from or");
    assert!(app.state().editor.is_offering());
    app.key_press(Key::Escape);
    app.run_ok();
    assert!(!app.state().editor.is_offering());
    assert_eq!(app.state().editor.text, "select * from or");
}

#[test]
fn mysql_names_are_quoted_its_way() {
    let mut app = editor_app("", Dialect::Mysql);
    app.state_mut().schema = SchemaIndex::new(vec!["order".into()]);
    focus_at(&mut app, 0);
    type_text(&mut app, "select * from or");
    app.key_press(Key::Tab);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from `order`");
}

/// A web page's space and one of no width, which a server takes for part of a name.
#[test]
fn what_can_t_be_seen_is_taken_out_of_what_s_pasted_and_typed() {
    let mut app = editor_app("", Dialect::Postgres);
    focus_at(&mut app, 0);
    app.event(Event::Paste("\u{feff}select\u{a0}'a\u{a0}b' \u{200b}from\u{a0}t".into()));
    app.run_ok();
    assert_eq!(app.state().editor.text, "select 'a\u{a0}b' from t");
    // ⌥Space, which is easily typed for a space, over a selection too.
    app.event(Event::Text("\u{a0}".into()));
    app.event(Event::Text("x\u{8}".into()));
    app.run_ok();
    assert_eq!(app.state().editor.text, "select 'a\u{a0}b' from t x");
    app.state_mut().editor.select(7..13);
    app.run_ok();
    app.event(Event::Paste("1\u{a0},\u{a0}'".into()));
    app.event(Event::Text("\u{a0}'".into()));
    app.run_ok();
    assert_eq!(app.state().editor.text, "select 1 , '\u{a0}' from t x", "kept in the quotes just opened");
}

#[test]
fn undo_takes_back_typing() {
    let mut app = editor_app("select 1", Dialect::Sqlite);
    focus_at(&mut app, 8);
    type_text(&mut app, "23");
    assert_eq!(app.state().editor.text, "select 123");
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select 1");
}

type Texts = Vec<(String, egui::Rect)>;
type Fills = Vec<(egui::Color32, egui::Rect)>;

/// The text and filled rectangles drawn, in the order drawn.
fn drawn(app: &Harness<'static, EditorApp>) -> (Texts, Fills) {
    fn walk(shape: &egui::Shape, texts: &mut Texts, fills: &mut Fills) {
        match shape {
            egui::Shape::Text(text) => {
                texts.push((text.galley.job.text.clone(), text.galley.rect.translate(text.pos.to_vec2())))
            }
            egui::Shape::Rect(rect) => fills.push((rect.fill, rect.rect)),
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, texts, fills)),
            _ => {}
        }
    }
    let (mut texts, mut fills) = (Vec::new(), Vec::new());
    for clipped in &app.output().shapes {
        walk(&clipped.shape, &mut texts, &mut fills);
    }
    (texts, fills)
}

/// An empty editor's 1 sits level with the hint, and its gutter runs the
/// editor's height as it does with text (2026-11-14: it was a sliver, with
/// the 1 above the hint).
#[test]
fn an_empty_editor_s_gutter_runs_its_height() {
    let app = editor_app("", Dialect::Postgres);
    let (texts, fills) = drawn(&app);
    let rect_of = |starts: &str| texts.iter().find(|t| t.0.starts_with(starts)).unwrap().1;
    let (one, hint) = (rect_of("1"), rect_of("-- Write SQL here"));
    assert!((one.center().y - hint.center().y).abs() < 1.0, "1 at {one:?}, the hint at {hint:?}");

    // The window is 600 tall, and the gutter is as tall as it.
    let panel = Palette::of(&app.ctx).panel;
    let gutter = fills.iter().filter(|(fill, rect)| *fill == panel && rect.right() <= one.right() + 10.0);
    assert!(gutter.clone().any(|(_, rect)| rect.height() > 550.0), "{:?}", gutter.collect::<Vec<_>>());
}

/// An editor on tables whose definitions say what joins them and what a status can be.
fn defined() -> Harness<'static, EditorApp> {
    let mut app = editor_app("", Dialect::Postgres);
    let schema = &mut app.state_mut().schema;
    schema.set_columns("orders", vec![("id".into(), "int8".into()), ("status".into(), "status".into())]);
    schema.add_links(vec![orders_to_customers()]);
    schema.set_values("orders", vec![("status".into(), vec!["new".into(), "paid".into(), "packed".into()])]);
    schema.set_values("customers", Vec::new());
    focus_at(&mut app, 0);
    app
}

/// Nobody asked for the list, so Enter is a new line, as if it weren't there; ↓ and Tab go
/// into it.
#[test]
fn a_list_that_opens_by_itself_leaves_enter_alone() {
    for (typed, first, second) in [
        ("select * from orders where status = ", "'new'", "'paid'"),
        ("select * from orders where status in (", "'new'", "'paid'"),
        ("select * from orders o join customers c on ", "c.id = o.customer_id", "c.id = o.customer_id"),
    ] {
        let pressed = |keys: &[Key]| {
            let mut app = defined();
            type_text(&mut app, typed);
            assert_eq!(offered(&app)[0], first, "{typed}");
            for key in keys {
                app.key_press(*key);
                app.run_ok();
            }
            app.state().editor.text.clone()
        };
        assert_eq!(pressed(&[Key::Enter]), format!("{typed}\n"));
        assert_eq!(pressed(&[Key::Tab]), format!("{typed}{first}"));
        assert_eq!(pressed(&[Key::ArrowDown, Key::Enter]), format!("{typed}{first}"));
        assert_eq!(pressed(&[Key::ArrowDown, Key::ArrowDown, Key::Enter]), format!("{typed}{second}"));
        assert_eq!(pressed(&[Key::Escape, Key::Enter]), format!("{typed}\n"));
    }
}

#[test]
fn a_line_that_s_clicked_goes_in() {
    let mut app = defined();
    type_text(&mut app, "select * from orders where status = ");
    let line = app.get_by_role_and_label(Role::ListBoxOption, "'paid'").rect().center();
    app.event(Event::PointerMoved(line));
    app.run_ok();
    for pressed in [true, false] {
        let (button, modifiers) = (egui::PointerButton::Primary, Modifiers::NONE);
        app.event(Event::PointerButton { pos: line, button, pressed, modifiers });
        app.run_ok();
    }
    assert_eq!(app.state().editor.text, "select * from orders where status = 'paid'");
    type_text(&mut app, " and");
    assert_eq!(app.state().editor.text, "select * from orders where status = 'paid' and");
}

/// None of it is shown as chosen until one is.
#[test]
fn a_list_that_opens_by_itself_has_none_chosen() {
    let chosen = |app: &Harness<'static, EditorApp>| -> Vec<String> {
        let all = app.query_all_by_role(Role::ListBoxOption);
        let selected = all.filter(|n| n.accesskit_node().toggled() == Some(egui::accesskit::Toggled::True));
        selected.filter_map(|n| n.accesskit_node().label()).collect()
    };
    let mut app = defined();
    type_text(&mut app, "select * from orders where status = ");
    assert_eq!(offered(&app), ["'new'", "'paid'", "'packed'"]);
    assert!(chosen(&app).is_empty(), "{:?}", chosen(&app));
    app.key_press(Key::ArrowUp);
    app.run_ok();
    assert_eq!(chosen(&app), ["'packed'"], "up from none is the last");
    app.key_press(Key::ArrowDown);
    app.run_ok();
    assert_eq!(chosen(&app), ["'new'"]);
    // Something typed is something asked for.
    let mut app = defined();
    type_text(&mut app, "select * from orders where status = p");
    assert_eq!(chosen(&app), ["'paid'"]);
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from orders where status = 'paid'");
}

#[test]
fn a_value_is_chosen_in_its_quotes_too() {
    let mut app = defined();
    type_text(&mut app, "select * from orders where status = 'pac");
    assert_eq!(offered(&app), ["'packed'"]);
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from orders where status = 'packed'");
    // Typed to the end, it's the writer's own, and Enter a new line.
    let mut app = defined();
    type_text(&mut app, "select * from orders where status = 'new'");
    assert!(!app.state().editor.is_offering());
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from orders where status = 'new'\n");
}

/// The definition comes after the columns: the list opens when it's there, and only where the
/// cursor still is.
#[test]
fn values_that_arrive_late_open_the_list() {
    for moved in [false, true] {
        let mut app = editor_app("", Dialect::Postgres);
        app.state_mut().schema.set_columns("orders", vec![("status".into(), "status".into())]);
        focus_at(&mut app, 0);
        type_text(&mut app, "select * from orders where status = ");
        assert!(!app.state().editor.is_offering());
        assert!(app.state().asked.contains(&"orders".to_owned()), "it's asked for");
        if moved {
            focus_at(&mut app, 3);
        }
        app.state_mut().schema.set_values("orders", vec![("status".into(), vec!["new".into()])]);
        app.run_ok();
        assert_eq!(app.state().editor.is_offering(), !moved);
    }
}

/// Moving through SQL that's there opens nothing.
#[test]
fn passing_a_place_with_values_opens_nothing() {
    let mut app = defined();
    app.state_mut().editor.text = "select * from orders where status =  and id = 1".to_owned();
    focus_at(&mut app, "select * from orders where status".len());
    for _ in 0..3 {
        app.key_press(Key::ArrowRight);
        app.run_ok();
        assert!(!app.state().editor.is_offering());
    }
    // Asked for, it does, with the first chosen.
    ctrl_space(&mut app);
    app.key_press(Key::Enter);
    app.run_ok();
    let text = &app.state().editor.text;
    assert!(text.starts_with("select * from orders where status = 'new'"), "{text}");
}

/// After FROM, JOIN and the like the tables come by themselves, for whoever wants one: Enter is
/// still a new line, and anything typed goes on as before.
#[test]
fn the_tables_that_come_after_from_leave_the_keys_alone() {
    for (typed, first, second) in [
        ("select * from ", "customers", "orders"),
        ("select id from orders where id in (select id from ", "customers", "orders"),
        ("delete from ", "customers", "orders"),
        ("select * from orders o join ", "customers c ON c.id = o.customer_id", "customers"),
    ] {
        let pressed = |keys: &[Key]| {
            let mut app = defined();
            type_text(&mut app, typed);
            assert_eq!(offered(&app)[..2], [first, second], "{typed}");
            for key in keys {
                app.key_press(*key);
                app.run_ok();
            }
            assert!(!app.state().editor.is_offering(), "{typed}: {keys:?}");
            app.state().editor.text.clone()
        };
        assert_eq!(pressed(&[Key::Enter]), format!("{typed}\n"));
        assert_eq!(pressed(&[Key::Escape]), typed);
        assert_eq!(pressed(&[Key::Tab]), format!("{typed}{first}"));
        assert_eq!(pressed(&[Key::ArrowDown, Key::Enter]), format!("{typed}{first}"));
        assert_eq!(pressed(&[Key::ArrowDown, Key::ArrowDown, Key::Enter]), format!("{typed}{second}"));
    }
    // A letter makes it the list it always was, with its first line chosen.
    let mut app = defined();
    type_text(&mut app, "select * from pl");
    assert_eq!(offered(&app), ["plans"]);
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select * from plans");
    // What's no table closes it, and ⌘↩ runs what's there.
    let mut app = defined();
    type_text(&mut app, "select * from (");
    assert!(!app.state().editor.is_offering(), "{:?}", offered(&app));
    let mut app = defined();
    type_text(&mut app, "select 1; delete from ");
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    app.run_ok();
    assert_eq!(app.state().runs, ["delete from"]);
    assert!(!app.state().editor.is_offering());
    // Nor does it open for who only passes by.
    let mut app = defined();
    app.state_mut().editor.text = "select * from  where id = 1".to_owned();
    focus_at(&mut app, "select * from".len());
    app.key_press(Key::ArrowRight);
    app.run_ok();
    assert!(!app.state().editor.is_offering());
}

/// Ctrl+Space after a `*` puts its columns there, and only then.
#[test]
fn a_star_is_written_out_when_it_s_asked_for() {
    let mut app = defined();
    app.state_mut()
        .schema
        .set_columns("customers", ["id", "email", "order"].map(|c| (c.into(), "text".into())).into());
    type_text(&mut app, "select * from customers where id = 1");
    app.key_press(Key::Escape);
    app.run_ok();
    focus_at(&mut app, "select *".len());
    assert!(!app.state().editor.is_offering());
    ctrl_space(&mut app);
    assert_eq!(offered(&app), ["id, email, \"order\""]);
    app.key_press(Key::Enter);
    app.run_ok();
    assert_eq!(app.state().editor.text, "select id, email, \"order\" from customers where id = 1");
    assert!(!app.state().editor.is_offering());
    // The cursor's after them.
    type_text(&mut app, ", 1");
    assert_eq!(app.state().editor.text, "select id, email, \"order\", 1 from customers where id = 1");
    // One of a table's, and Escape leaves it be.
    let text = "select c.* from customers c";
    let mut app = defined();
    app.state_mut().editor.text = text.to_owned();
    focus_at(&mut app, "select c.*".len());
    ctrl_space(&mut app);
    assert_eq!(offered(&app), ["c.id, c.email"]);
    app.key_press(Key::Escape);
    app.run_ok();
    assert_eq!((app.state().editor.text.as_str(), app.state().editor.is_offering()), (text, false));
    // It goes as the cursor does.
    ctrl_space(&mut app);
    assert!(app.state().editor.is_offering());
    app.key_press(Key::ArrowRight);
    app.run_ok();
    assert!(!app.state().editor.is_offering(), "{:?}", offered(&app));
}

/// Asked for before the columns are read, the list opens once they are, and stays (it closed in
/// the next frame until 2026-12-30).
#[test]
fn a_list_asked_for_too_early_opens_and_stays() {
    for (text, at, wanted) in [
        ("select * from plans", "select *", "id, name"),
        ("select  from plans", "select ", "id"),
        ("select p. from plans p", "select p.", "id"),
    ] {
        let mut app = editor_app(text, Dialect::Postgres);
        focus_at(&mut app, at.len());
        ctrl_space(&mut app);
        assert!(app.state().asked.contains(&"plans".to_owned()), "{text}: it's asked for");
        let columns = vec![("id".into(), "integer".into()), ("name".into(), "text".into())];
        app.state_mut().schema.set_columns("plans", columns);
        for _ in 0..4 {
            app.run_ok();
            assert_eq!(offered(&app)[0], wanted, "{text}");
        }
        app.key_press(Key::Enter);
        app.run_ok();
        let whole = if at.ends_with('*') {
            text.replace('*', wanted)
        } else {
            text.replacen(at, &format!("{at}{wanted}"), 1)
        };
        assert_eq!(app.state().editor.text, whole);
    }
}
