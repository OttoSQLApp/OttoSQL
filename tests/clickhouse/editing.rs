//! Changing rows in the window (design/clickhouse-editing.html, all A): what can't be changed says
//! why, the preview has each change in words over the one statement that makes them, and that
//! statement is what's run, to the letter. What the server does with it is tested beside the
//! driver (src/db/clickhouse_driver/tests/changing.rs).

use std::time::Duration;

use super::*;

/// Visits, in two pieces until the server puts them together, and a view that adds them up.
const VISITS: &str = "
CREATE TABLE events (id UInt32) ENGINE = MergeTree ORDER BY id;
CREATE TABLE visits (id UInt32, page String, price Nullable(Decimal(9, 2)), times UInt8 DEFAULT 1)
    ENGINE = MergeTree ORDER BY id;
INSERT INTO visits (id, page, price) SELECT number + 1, 'page ' || toString(number + 1), number FROM numbers(5);
INSERT INTO visits (id, page, price) SELECT number + 6, 'page ' || toString(number + 6), number FROM numbers(5);
CREATE VIEW recent AS SELECT * FROM visits;
CREATE TABLE sums (page String, times UInt64) ENGINE = SummingMergeTree ORDER BY page;
CREATE MATERIALIZED VIEW visits_by_page TO sums AS SELECT page, times FROM visits;
CREATE TABLE lines (id UInt32, note String) ENGINE = Log;
INSERT INTO lines VALUES (1, 'one')
";

fn visits(environment: Environment) -> Option<(Site, WorkspaceApp)> {
    let mut site = Site::new(VISITS)?;
    site.config.environment = environment;
    let app = site.window(Theme::Light, 1.0);
    Some((site, app))
}

/// Puts the cursor `down` rows and `right` columns in.
fn go(app: &mut WorkspaceApp, down: usize, right: usize) {
    app.get_by_role(Role::Grid).focus();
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

/// Types `text` over what's in the cell.
fn edit(app: &mut WorkspaceApp, down: usize, right: usize, text: &str) {
    go(app, down, right);
    app.key_press(Key::Enter);
    app.run_ok();
    typed(app, text);
}

fn typed(app: &mut WorkspaceApp, text: &str) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.key_press(Key::Backspace);
    app.event(Event::Text(text.into()));
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();
}

pub(super) fn press_button(app: &mut WorkspaceApp, label: &str) {
    app.get_by_role_and_label(Role::Button, label).click();
    app.run_ok();
}

pub(super) fn save(app: &mut WorkspaceApp) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::S);
    app.run_ok();
}

/// Commit, on a connection that doesn't ask, and the rows as they are after it.
fn commit(app: &mut WorkspaceApp, says: &str) {
    save(app);
    made(app, says);
    settled(app);
}

/// Waits for what's said once the server is done. It makes a change when it has a thread for it: of
/// ten rows, half were changed at once and the others 12 s later, with other tests before them
/// (30 Dec 2026).
fn made(app: &mut WorkspaceApp, says: &str) {
    wait_until_within(app, says, Duration::from_secs(60), |a| said(a, says));
}

fn settled(app: &mut WorkspaceApp) {
    wait_until(app, "the rows again", |a| {
        let s = a.state().stats();
        s.cache.rows > 0 && s.cache.loading == 0
    });
}

/// Every label with all of `words` in it, whole.
pub(super) fn labels(app: &WorkspaceApp, words: &str) -> Vec<String> {
    let all = app.query_all_by_role(Role::Label);
    let text = all.filter_map(|node| node.accesskit_node().value().or(node.accesskit_node().label()));
    text.filter(|text| text.contains(words)).collect()
}

/// The changes as the preview has them in words, or the statement for a new row.
fn listed_changes(app: &WorkspaceApp) -> Vec<String> {
    let crosses: Vec<f32> = app
        .query_all_by_role_and_label(Role::Button, "Drop this change")
        .map(|cross| cross.rect().center().y)
        .collect();
    let labels: Vec<(egui::Rect, String)> = app
        .query_all_by_role(Role::Label)
        .filter_map(|node| Some((node.rect(), node.accesskit_node().value()?)))
        .filter(|(_, text)| !["INSERT", "UPDATE", "DELETE"].contains(&text.as_str()))
        .collect();
    let beside = |y: f32| labels.iter().find(|(rect, _)| rect.top() - 4.0 < y && y < rect.bottom() + 4.0);
    crosses.into_iter().filter_map(|y| Some(beside(y)?.1.clone())).collect()
}

/// What the server says it was asked to change, oldest first, without what an INSERT put in, which
/// its log leaves out.
pub(super) fn ran(site: &Site) -> Vec<String> {
    site.run("SYSTEM FLUSH LOGS query_log");
    let sql = "SELECT query FROM system.query_log WHERE current_database = currentDatabase() \
               AND type = 'QueryStart' AND is_initial_query AND query_kind IN ('Insert', 'Alter', 'Delete', 'Update') \
               AND positionCaseInsensitive(query, 'ottosql') = 0 AND query LIKE '%`.`%' ORDER BY event_time_microseconds";
    site.column(sql).iter().map(|sql| without_values(sql)).collect()
}

fn without_values(sql: &str) -> String {
    sql.split_once("VALUES").map_or(sql, |(start, _)| start).trim().trim_end_matches(';').to_owned()
}

/// The runs history has of commits, newest first: their SQL.
pub(super) fn kept(app: &mut WorkspaceApp) -> Vec<String> {
    let key = ottosql::workspace::HISTORY;
    app.key_press_modifiers(key.modifiers, key.logical_key);
    app.run_ok();
    let lines = |a: &WorkspaceApp| -> Vec<String> {
        a.query_all_by_role(Role::ListBoxOption)
            .filter_map(|n| n.accesskit_node().label())
            .filter(|l| l.as_bytes().get(2) == Some(&b':') && l.as_bytes().get(5) == Some(&b':'))
            .collect()
    };
    wait_until(app, "what's been run", |a| !lines(a).is_empty());
    let mut all = Vec::new();
    for line in lines(app) {
        app.get_by_role_and_label(Role::ListBoxOption, &line).click();
        app.run_ok();
        let sql = app.get_by_role_and_label(Role::Code, "SQL").accesskit_node().value();
        all.push(sql.unwrap_or_default());
    }
    all
}

/// Edited, added and deleted in the grid as anywhere, and saved; the grid shows it all after.
#[test]
fn rows_are_changed_as_in_any_other_database() {
    let Some((site, mut app)) = visits(Environment::Dev) else { return };
    open(&mut app, "visits");
    assert!(has(&app, Role::Button, "Insert"), "the strip offers it");
    edit(&mut app, 2, 1, "it's 'new'\\");
    go(&mut app, 7, 2);
    press(&mut app, Command::SetNull);
    go(&mut app, 9, 1);
    press(&mut app, Command::DeleteRows);
    assert_eq!(staged(&app), 3);
    assert!(said(&app, "3 changes pending in 1 table"));
    assert!(!said(&app, "the server goes through"), "ten rows are nothing to speak of");
    // A new row, which is left the default of what it isn't given.
    press(&mut app, Command::AddRow);
    typed(&mut app, "42");
    assert!(said(&app, "4 changes pending in 1 table"));
    commit(&mut app, "Committed 4 changes in 1 table · ");
    assert_eq!(staged(&app), 0);
    assert!(said(&app, "it's 'new'\\") && said(&app, "42") && !said(&app, "page 10"));
    let rows = "SELECT concat(toString(id), '|', page, '|', ifNull(toString(price), 'NULL'), '|', toString(times)) \
                FROM visits WHERE id IN (3, 8, 10, 42) ORDER BY id";
    assert_eq!(site.column(rows), ["3|it's 'new'\\|2|1", "8|page 8|NULL|1", "42||NULL|1"]);
    assert_eq!(site.column("SELECT toString(count()) FROM visits"), ["10"]);
    // And again, on rows the server has rewritten meanwhile.
    edit(&mut app, 2, 1, "newer");
    commit(&mut app, "Committed 1 change in 1 table · ");
    assert_eq!(site.column("SELECT page FROM visits WHERE id = 3"), ["newer"]);
}

/// What can't be changed says why when it's tried, and what to do about it.
#[test]
fn what_can_t_be_changed_says_why() {
    let Some((_site, mut app)) = visits(Environment::Dev) else { return };
    open(&mut app, "visits");
    go(&mut app, 2, 0);
    app.key_press(Key::Enter);
    app.run_ok();
    let why = "id is part of how this table is sorted, so ClickHouse can't change it. Insert the row again \
               with the new value, and delete this one.";
    assert!(said(&app, why), "{:?}", painted(&app).iter().map(|p| &p.0).collect::<Vec<_>>());
    assert_eq!(staged(&app), 0);
    // It can be given to a new row.
    press(&mut app, Command::AddRow);
    typed(&mut app, "77");
    assert_eq!(staged(&app), 1);
    // What doesn't fit keeps the cell open.
    app.key_press(Key::Escape);
    edit(&mut app, 3, 3, "300");
    let why = "300 doesn't fit in times (UInt8): ClickHouse would store 44.";
    assert!(said(&app, why), "{:?}", painted(&app).iter().map(|p| &p.0).collect::<Vec<_>>());
    assert_eq!(staged(&app), 1);
    app.key_press(Key::Escape);
    app.run_ok();
    for (table, why) in [
        ("recent", "Views can't be edited here yet."),
        ("lines", "ClickHouse can add rows to a Log table, but not change or delete them."),
    ] {
        open(&mut app, table);
        let cell = painted(&app).into_iter().find(|(text, ..)| text == "one" || text == "page 1").unwrap().2;
        double_click_at(&mut app, cell.center());
        assert!(said(&app, why), "{table}: {:?}", painted(&app).iter().map(|p| &p.0).collect::<Vec<_>>());
    }
}

/// Text with a byte in it that's no letter shows it as `\xFF`. Typing over it is fine, and keeping
/// a part of it isn't, as those would be four letters then.
#[test]
fn a_byte_that_s_no_letter_isn_t_saved_as_four() {
    let Some((site, mut app)) = visits(Environment::Dev) else { return };
    site.run("INSERT INTO visits (id, page) VALUES (0, 'caf\\xE9')");
    open(&mut app, "visits");
    assert!(said(&app, "caf\\xE9"));
    edit(&mut app, 0, 1, "caf\\xE9 noir");
    assert_eq!(staged(&app), 0, "it stays open");
    typed(&mut app, "café noir");
    assert_eq!(staged(&app), 1);
    commit(&mut app, "Committed 1 change");
    assert_eq!(site.column("SELECT page FROM visits WHERE id = 0"), ["café noir"]);
}

/// Preview SQL has a line for each change, whose × takes back that one; under them the statement
/// that makes them all. What's shown there is what the server is sent, and what history keeps.
#[test]
fn what_the_preview_shows_is_what_runs() {
    let Some((site, mut app)) = visits(Environment::Dev) else { return };
    open(&mut app, "visits");
    edit(&mut app, 2, 1, "three");
    edit(&mut app, 2, 2, "39.90");
    edit(&mut app, 6, 1, "seven");
    go(&mut app, 8, 1);
    press(&mut app, Command::DeleteRows);
    press(&mut app, Command::AddRow);
    typed(&mut app, "42");
    press_button(&mut app, "Preview SQL");
    // Asked again after each change: what was said of the first ones stands until the last is heard.
    let work = "One statement makes all 4. The server goes through 10 rows for it.";
    wait_until(&mut app, "how much work it is", |a| !labels(a, work).is_empty());
    assert!(said(&app, "VISITS · 2 STATEMENTS"), "{:?}", painted(&app));
    assert!(said(&app, "ALTER TABLE") && said(&app, "all_1_1_0"), "the SQL is in sight, without scrolling");
    let view = "visits_by_page copies rows as they come in. It won't see what you change or delete here.";
    assert!(!labels(&app, view).is_empty());
    let lines = listed_changes(&app);
    assert_eq!(
        lines[1..],
        [
            "page: page 3 → three · row 3, id 3",
            "price: 2 → 39.90 · row 3, id 3",
            "page: page 7 → seven · row 7, id 7",
            "row 9, id 9 · page 9, 3, 1",
        ]
    );
    assert!(lines[0].starts_with("INSERT INTO ") && lines[0].ends_with("(42);"), "{}", lines[0]);

    // Taking one cell's back leaves the other's of its row.
    let drops: Vec<_> = app.query_all_by_role_and_label(Role::Button, "Drop this change").collect();
    drops[2].click();
    drop(drops);
    app.run_ok();
    assert_eq!(staged(&app), 4);
    assert_eq!(listed_changes(&app).len(), 4);
    assert!(!labels(&app, "One statement makes all 3.").is_empty());
    assert!(!labels(&app, "ALTER TABLE").concat().contains("39.90"));

    let shown = [listed_changes(&app)[0].clone(), labels(&app, "ALTER TABLE").concat()];
    assert!(shown[1].contains("_row_exists = multiIf("), "{}", shown[1]);
    commit(&mut app, "Committed 4 changes in 1 table");
    assert_eq!(ran(&site), shown.each_ref().map(|sql| without_values(sql)));
    assert_eq!(kept(&mut app), [shown.join("\n")]);
    assert_eq!(site.column("SELECT page FROM visits WHERE id IN (3, 7, 9) ORDER BY id"), ["three", "seven"]);
}

/// One row's is written plainly, as anyone would write it.
#[test]
fn one_change_is_one_plain_statement() {
    let Some((site, mut app)) = visits(Environment::Dev) else { return };
    open(&mut app, "visits");
    edit(&mut app, 2, 1, "three");
    press_button(&mut app, "Preview SQL");
    wait_until(&mut app, "how much work it is", |a| !labels(a, "The server goes through").is_empty());
    assert!(said(&app, "The statement that makes it."));
    let name = site.name();
    let shown = labels(&app, "ALTER TABLE").concat();
    assert_eq!(
        shown,
        format!(
            "ALTER TABLE `{name}`.`visits` UPDATE `page` = 'three' WHERE `id` = 3 AND _part = 'all_1_1_0' \
             AND _part_offset = 2;"
        )
    );
    commit(&mut app, "Committed 1 change");
    assert_eq!(ran(&site), [without_values(&shown)]);
}

/// The server has moved the row since. With the preview open nothing's run: it shows the new
/// statement, and Commit runs that one.
#[test]
fn a_statement_that_had_to_change_is_shown_before_it_s_run() {
    let Some((site, mut app)) = visits(Environment::Dev) else { return };
    open(&mut app, "visits");
    edit(&mut app, 6, 1, "seven");
    press_button(&mut app, "Preview SQL");
    let before = labels(&app, "ALTER TABLE").concat();
    assert!(before.contains("'all_2_2_0' AND _part_offset = 1"), "{before}");
    site.run("OPTIMIZE TABLE visits FINAL");
    save(&mut app);
    wait_until(&mut app, "the new one", |a| labels(a, "ALTER TABLE").concat().contains("'all_1_2_1'"));
    let shown = labels(&app, "ALTER TABLE").concat();
    assert!(shown.contains("_part_offset = 6"), "{shown}");
    assert_eq!(staged(&app), 1);
    let bar = "The server has moved row 7, so its SQL is different now. Look at it, then commit again.";
    assert!(said(&app, bar), "{:?}", painted(&app).iter().map(|p| &p.0).collect::<Vec<_>>());
    assert_eq!(site.column("SELECT page FROM visits WHERE id = 7"), ["page 7"]);
    assert!(ran(&site).is_empty(), "nothing was sent");
    commit(&mut app, "Committed 1 change in 1 table");
    assert_eq!(ran(&site), [without_values(&shown)]);
    assert_eq!(kept(&mut app), [shown]);
    assert_eq!(site.column("SELECT page FROM visits WHERE id = 7"), ["seven"]);
}

/// With the preview closed nobody's reading the SQL, so it goes after the row by itself. History
/// has what ran, and not what didn't.
#[test]
fn a_row_that_was_moved_is_gone_after() {
    let Some((site, mut app)) = visits(Environment::Dev) else { return };
    open(&mut app, "visits");
    edit(&mut app, 6, 1, "seven");
    go(&mut app, 8, 1);
    press(&mut app, Command::DeleteRows);
    site.run("OPTIMIZE TABLE visits FINAL");
    commit(&mut app, "Committed 2 changes in 1 table");
    assert_eq!(site.column("SELECT page FROM visits WHERE id IN (7, 9)"), ["seven"]);
    let sent = ran(&site);
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert!(sent[0].contains("'all_1_2_1'"), "{sent:#?}");
    let kept = kept(&mut app);
    assert_eq!(kept.iter().map(|sql| without_values(sql)).collect::<Vec<_>>(), sent);
}

/// Reloading shows where the rows are now, and the changes staged go along: they're drawn on the
/// same rows, and saved to them.
#[test]
fn staged_changes_go_along_when_the_table_is_read_again() {
    let Some((site, mut app)) = visits(Environment::Dev) else { return };
    open(&mut app, "visits");
    edit(&mut app, 6, 1, "seven");
    go(&mut app, 8, 1);
    press(&mut app, Command::DeleteRows);
    site.run("INSERT INTO visits (id, page) VALUES (0, 'first');\nOPTIMIZE TABLE visits FINAL");
    press(&mut app, Command::Refresh);
    settled(&mut app);
    wait_until(&mut app, "the new row", |a| said(a, "first"));
    assert!(said(&app, "seven") && !said(&app, "page 7"), "drawn on its row");
    press_button(&mut app, "Preview SQL");
    assert_eq!(listed_changes(&app), ["page: page 7 → seven · row 8, id 7", "row 10, id 9 · page 9, 3, 1"]);
    assert!(labels(&app, "ALTER TABLE").concat().contains("all_1_3_1"));
    // Undone and redone, they're where the rows are too.
    app.get_by_role(Role::Grid).focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    assert_eq!(listed_changes(&app), ["page: page 7 → seven · row 8, id 7"]);
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::Z);
    app.run_ok();
    assert_eq!(listed_changes(&app).len(), 2);
    commit(&mut app, "Committed 2 changes");
    assert_eq!(site.column("SELECT page FROM visits WHERE id IN (7, 9)"), ["seven"]);
}

/// Someone else changed the row: nothing's saved, and which row it is.
#[test]
fn a_row_someone_else_changed_is_named() {
    let Some((site, mut app)) = visits(Environment::Dev) else { return };
    open(&mut app, "visits");
    edit(&mut app, 6, 1, "seven");
    edit(&mut app, 1, 1, "two");
    site.run("ALTER TABLE visits UPDATE price = 9 WHERE id = 7 SETTINGS mutations_sync = 1");
    save(&mut app);
    wait_until(&mut app, "why not", |a| {
        said(a, "Nothing was saved: row 7 is no longer as you see it. Reload the table to see what it is now")
    });
    assert_eq!(staged(&app), 2);
    assert_eq!(site.column("SELECT page FROM visits WHERE id IN (2, 7) ORDER BY id"), ["page 2", "page 7"]);
}

/// On Staging and Prod it's asked first, as anywhere, and what's said is what there is here:
/// no transactions.
#[test]
fn the_question_on_prod_says_what_there_is_no_way_back_from() {
    let Some((site, mut app)) = visits(Environment::Prod) else { return };
    open(&mut app, "visits");
    let partway = "ClickHouse has no transactions. If it fails partway, some changes may already be saved.";
    let first = "ClickHouse has no transactions. The new row is saved first, then the other change. If that \
                 fails, the row stays.";
    edit(&mut app, 2, 1, "three");
    let ask = |app: &mut WorkspaceApp, title: &str| {
        save(app);
        wait_until(app, title, |a| said(a, title));
    };
    ask(&mut app, "Commit 1 change to “web stats”?");
    assert!(!labels(&app, partway).is_empty(), "{:?}", painted(&app));
    press_button(&mut app, "Cancel");
    go(&mut app, 0, 0);
    press(&mut app, Command::AddRow);
    typed(&mut app, "42");
    ask(&mut app, "Commit 2 changes to “web stats”?");
    assert!(!labels(&app, first).is_empty(), "{:?}", painted(&app));
    assert!(ran(&site).is_empty());
    let commits: Vec<_> = app.query_all_by_role_and_label(Role::Button, "Commit").collect();
    commits.last().unwrap().click();
    drop(commits);
    made(&mut app, "Committed 2 changes in 1 table");
    assert_eq!(site.column("SELECT toString(count()) FROM visits WHERE page = 'three' OR id = 42"), ["2"]);
}

/// From 10 million rows the bar says how many there are to go through; from 100 million it's
/// asked first on Dev too. New rows are no such work.
#[test]
fn a_lot_of_work_is_told_and_asked_about() {
    let Some((site, mut app)) = visits(Environment::Dev) else { return };
    site.run(
        "CREATE TABLE some (day UInt8, seen UInt8) ENGINE = MergeTree ORDER BY day;
         CREATE TABLE many (day UInt8, seen UInt8) ENGINE = MergeTree ORDER BY day;
         INSERT INTO some SELECT 1, 1 FROM numbers(10000000);
         INSERT INTO many SELECT 1, 1 FROM numbers(100000000);
         OPTIMIZE TABLE some FINAL;
         OPTIMIZE TABLE many FINAL",
    );
    press(&mut app, Command::Refresh);
    wait_until(&mut app, "the new tables", |a| listed(a, "many"));
    open(&mut app, "some");
    press(&mut app, Command::AddRow);
    typed(&mut app, "2");
    assert!(said(&app, "1 change pending") && !said(&app, "the server goes through"));
    edit(&mut app, 3, 1, "2");
    wait_until(&mut app, "how much", |a| said(a, "· the server goes through 10,000,000 rows"));
    commit(&mut app, "Committed 2 changes in 1 table");

    open(&mut app, "many");
    edit(&mut app, 3, 1, "2");
    // Pressed before that's known, it waits for it.
    save(&mut app);
    wait_until(&mut app, "the question", |a| said(a, "Commit 1 change to “web stats”?"));
    assert!(said(&app, "· the server goes through 100,000,000 rows"));
    let long = "To make it, the server goes through 100,000,000 rows, which can take a while.";
    assert!(!labels(&app, long).is_empty(), "{:?}", painted(&app));
    press_button(&mut app, "Cancel");
    assert_eq!(staged(&app), 1);
    assert_eq!(site.column("SELECT toString(count()) FROM many WHERE seen = 2"), ["0"]);
    // Everything together, for once: it takes as long as it says.
    save(&mut app);
    wait_until(&mut app, "the question", |a| said(a, "Commit 1 change to “web stats”?"));
    let commits: Vec<_> = app.query_all_by_role_and_label(Role::Button, "Commit").collect();
    commits.last().unwrap().click();
    drop(commits);
    let within = Duration::from_secs(60);
    wait_until_within(&mut app, "the commit", within, |a| said(a, "Committed 1 change in 1 table · "));
    assert_eq!(site.column("SELECT toString(count()) FROM many WHERE seen = 2"), ["1"]);
}

/// Sixteen pieces of nine rows, of which a change takes a third of a second for each it goes
/// through: 2.7 s for a piece, and 26.3 works on 12 of them at once.
const SLOW: &str = "
CREATE TABLE events (id UInt32) ENGINE = MergeTree ORDER BY id;
CREATE TABLE t (id UInt32, name String, slow UInt8) ENGINE = MergeTree PARTITION BY intDiv(id, 10) ORDER BY id;
INSERT INTO t SELECT number, 'x', 0 FROM numbers(160) WHERE number % 10 < 9;
ALTER TABLE t MODIFY COLUMN slow UInt8 MATERIALIZED sleepEachRow(0.3) + length(name) * 0
";

/// While it goes on it says how far it is, with Stop beside it, and nothing can be staged or
/// taken back. Stopped, it says what's saved, which isn't staged any more.
#[test]
fn a_long_commit_can_be_followed_and_stopped() {
    let Some(site) = Site::new(SLOW) else { return };
    let mut app = site.window(Theme::Light, 1.0);
    open(&mut app, "t");
    for piece in 0..16 {
        edit(&mut app, piece * 9, 1, "changed");
    }
    assert_eq!(staged(&app), 16);
    save(&mut app);
    let percent = |label: String| label.starts_with("Committing… ") && label.ends_with('%');
    wait_until(&mut app, "how far it is", |a| {
        let buttons = a.query_all_by_role(Role::Button);
        buttons.filter_map(|b| b.accesskit_node().label()).any(percent)
    });
    assert!(!has(&app, Role::Button, "Preview SQL") && !has(&app, Role::Button, "Discard"));
    // Nothing goes in or out meanwhile.
    app.get_by_role(Role::Grid).focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    assert!(said(&app, "Committing; editing resumes when it's done."));
    press(&mut app, Command::DeleteRows);
    assert_eq!(staged(&app), 16);
    press_button(&mut app, "Stop");
    // Unless none was begun, as with other tests in the way.
    wait_until(&mut app, "what it waits for", |a| {
        let waits = said(a, "· ClickHouse has to finish the part of the table it's on");
        waits && has(a, Role::Button, "Stopping…") || said(a, "Stopped. ")
    });
    wait_until(&mut app, "that it's stopped", |a| said(a, "Stopped. "));
    assert!(!said(&app, "Commit failed"));
    let left = staged(&app);
    let made = || site.column("SELECT toString(count()) FROM t WHERE name = 'changed'");
    assert_eq!(made(), [(16 - left).to_string()]);
    let words = match left {
        16 => "Stopped. Nothing was saved. The changes are still pending.".to_owned(),
        15 => "Stopped. 1 of the 16 changes is saved. The other 15 are still pending.".to_owned(),
        1 => "Stopped. 15 of the 16 changes are saved. The last one is still pending.".to_owned(),
        _ => {
            format!("Stopped. {} of the 16 changes are saved. The other {left} are still pending.", 16 - left)
        }
    };
    assert!(said(&app, &words), "{left}: {:?}", painted(&app).iter().map(|p| &p.0).collect::<Vec<_>>());
    // What's left goes in later, on the rows as they are by then. Quickly, as the server has few
    // hands for it, and other tests wait for them; as this one does for those that others have.
    settled(&mut app);
    site.run("ALTER TABLE t MODIFY COLUMN slow UInt8 MATERIALIZED length(name)");
    save(&mut app);
    let began = std::time::Instant::now();
    while staged(&app) > 0 {
        app.step();
        std::thread::sleep(Duration::from_millis(10));
        assert!(
            began.elapsed() < Duration::from_secs(120),
            "{} of the {left} left aren't in: {:?}",
            staged(&app),
            painted(&app).iter().map(|p| &p.0).filter(|t| t.len() > 12).collect::<Vec<_>>()
        );
    }
    assert_eq!(made(), ["16"]);
}

/// The new row is in and a change couldn't be made: it says which, in the server's words, and
/// only what isn't saved is staged still.
#[test]
fn what_s_half_saved_is_told_and_no_longer_staged() {
    let Some(site) = Site::new(
        "CREATE TABLE events (id UInt32) ENGINE = MergeTree ORDER BY id;
         CREATE TABLE t (id UInt32, n Int32,
             twice Int32 MATERIALIZED if(n = 13, throwIf(n = 13, 'not 13'), n * 2)) ENGINE = MergeTree ORDER BY id;
         INSERT INTO t (id, n) SELECT number, 1 FROM numbers(5)",
    ) else {
        return;
    };
    let mut app = site.window(Theme::Light, 1.0);
    open(&mut app, "t");
    edit(&mut app, 2, 1, "13");
    press(&mut app, Command::AddRow);
    typed(&mut app, "42");
    save(&mut app);
    made(&mut app, "The new row is saved. The other change isn't: ");
    assert!(said(&app, "not 13"), "{:?}", painted(&app).iter().map(|p| &p.0).collect::<Vec<_>>());
    assert!(!said(&app, "Commit failed"));
    settled(&mut app);
    assert_eq!(staged(&app), 1);
    assert_eq!(site.column("SELECT toString(count()) FROM t WHERE id = 42"), ["1"]);
    // Put right, the rest goes in, and the new row not again.
    edit(&mut app, 2, 1, "14");
    commit(&mut app, "Committed 1 change");
    assert_eq!(site.column("SELECT toString(n) FROM t WHERE id IN (2, 42) ORDER BY id"), ["14", "0"]);
}

/// The connection goes while it's being made. Nobody can say whether it was, so it's said that it
/// may have been, and nothing's sent again by itself.
#[test]
fn a_connection_lost_meanwhile_leaves_it_in_doubt() {
    let Some(mut site) = Site::new(VISITS) else { return };
    let straight = site.config.server.clone();
    let proxy = Proxy::to(&straight.host, straight.port);
    (site.config.server.host, site.config.server.port) = ("127.0.0.1".into(), proxy.port);
    let mut app = site.window(Theme::Light, 1.0);
    site.config.server = straight;
    open(&mut app, "visits");
    edit(&mut app, 2, 1, "three");
    proxy.lose("ALTER TABLE", Lose::Answer);
    save(&mut app);
    wait_until(&mut app, "that it's lost", |a| {
        said(
            a,
            "The connection was lost, and the server may still be making the changes. Check before committing again.",
        )
    });
    assert_eq!(staged(&app), 1);
    assert!(!proxy.still_to_lose());
    assert_eq!(ran(&site).len(), 1, "sent once");
    // It was asked for, and the server goes on with it.
    let made = |_: &WorkspaceApp| site.column("SELECT page FROM visits WHERE id = 3") == ["three"];
    wait_until_within(&mut app, "the change", Duration::from_secs(60), made);
}

/// What the bar, the preview and the question look like, in both themes.
#[test]
fn render_the_editing() {
    let Some(dir) = render_dir() else { return };
    let Some(site) = Site::new(super::WEB_STATS) else { return };
    let Some(slow) = Site::new(SLOW) else { return };
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let mut site_of = site.config.clone();
        site_of.environment = Environment::Prod;
        let size = egui::vec2(1280.0, 800.0);
        let mut app = workspace_with(site_of, Some(site.password.clone()), theme, 2.0, size);
        wait_until(&mut app, "the tables list", |a| listed(a, "events"));
        let shot = |app: &mut WorkspaceApp, what: &str| {
            app.render().unwrap().save(dir.join(format!("ch-edit-{what}-{name}.png"))).unwrap()
        };
        open(&mut app, "events");
        edit(&mut app, 2, 2, "buy");
        edit(&mut app, 2, 4, "39.9");
        go(&mut app, 9, 2);
        press(&mut app, Command::DeleteRows);
        press(&mut app, Command::AddRow);
        typed(&mut app, "2026-12-01");
        shot(&mut app, "changes");
        press_button(&mut app, "Preview SQL");
        wait_until(&mut app, "how much work it is", |a| !labels(a, "The server goes through").is_empty());
        shot(&mut app, "preview");
        save(&mut app);
        wait_until(&mut app, "the question", |a| said(a, "Commit 4 changes to"));
        shot(&mut app, "question");
        press_button(&mut app, "Cancel");
        press_button(&mut app, "Hide SQL");
        go(&mut app, 3, 0);
        app.key_press(Key::Enter);
        app.run_ok();
        shot(&mut app, "sorted");
        drop(app);

        let mut app = slow.window(theme, 2.0);
        open(&mut app, "t");
        for piece in (0..16).rev() {
            edit(&mut app, piece * 9, 1, &format!("changed {name}"));
        }
        save(&mut app);
        wait_until(&mut app, "how far it is", |a| a.query_by_label_contains("Committing… ").is_some());
        shot(&mut app, "running");
        press_button(&mut app, "Stop");
        wait_until(&mut app, "what it waits for", |a| said(a, "has to finish") || said(a, "Stopped. "));
        shot(&mut app, "stopping");
        wait_until(&mut app, "that it's stopped", |a| said(a, "Stopped. "));
        shot(&mut app, "stopped");
    }
}
