//! Making and changing tables in the window (design/clickhouse-tables.html, 1B 2A 3A 4A): a new
//! one says how it keeps its rows, an index is picked by what it's for, what a table is kept by
//! stays, and what's shown is what's run. What the server does with it is tested beside the
//! driver (src/db/clickhouse_driver/tests/altering.rs).

use std::time::Duration;

use super::*;

fn click(app: &mut WorkspaceApp, role: Role, label: &str) {
    app.get_by_role_and_label(role, label).scroll_to_me();
    app.run_ok();
    app.get_by_role_and_label(role, label).click();
    app.run_ok();
}

fn new_table(app: &mut WorkspaceApp, name: &str) {
    let ctx = app.ctx.clone();
    app.state_mut().workspace.as_mut().unwrap().menu_command(Command::NewTable, &ctx);
    app.run_ok();
    app.event(Event::Text(name.into()));
    app.run_ok();
}

/// Types over what the cell editor has.
fn type_over(app: &mut WorkspaceApp, text: &str, then: Key) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text(text.into()));
    app.key_press(then);
    app.run_ok();
}

fn add_column(app: &mut WorkspaceApp, name: &str, type_name: &str) {
    click(app, Role::Button, "Add a column");
    type_over(app, name, Key::Tab);
    type_over(app, type_name, Key::Enter);
}

/// Opens a menu by what it says now, and picks from it.
fn pick(app: &mut WorkspaceApp, menu: &str, option: &str) {
    app.get_by_role_and_label(Role::ComboBox, menu).scroll_to_me();
    app.run_ok();
    click(app, Role::ComboBox, menu);
    app.run_ok();
    // In a long menu it's scrolled to first.
    for clicks in [false, true] {
        let found = app.query_all_by_label(option).find(|n| n.accesskit_node().role() == Role::Button);
        let found = found.unwrap_or_else(|| panic!("no {option} in {menu}"));
        if clicks {
            found.click()
        } else {
            found.scroll_to_me()
        }
        app.run_ok();
    }
}

/// Types over a column's name.
fn rename(app: &mut WorkspaceApp, column: &str, to: &str) {
    app.get_by_role_and_label(Role::Row, column).focus();
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();
    type_over(app, to, Key::Enter);
}

/// Types over a column's type.
fn retype(app: &mut WorkspaceApp, column: &str, to: &str) {
    app.get_by_role_and_label(Role::Row, column).focus();
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();
    app.key_press(Key::Tab);
    app.run_ok();
    type_over(app, to, Key::Enter);
}

/// What's drawn in a row, left to right.
fn in_row(app: &WorkspaceApp, label: &str) -> String {
    let row = app.get_by_role_and_label(Role::Row, label).rect();
    let mut texts: Vec<(f32, String)> = painted(app)
        .into_iter()
        .filter(|(_, _, rect)| row.contains(rect.center()))
        .map(|(text, _, rect)| (rect.left(), text))
        .collect();
    texts.sort_by(|a, b| a.0.total_cmp(&b.0));
    texts.into_iter().map(|(_, text)| text).collect::<Vec<_>>().join(" | ")
}

/// Where a row has `text`.
fn cell_at(app: &WorkspaceApp, label: &str, text: &str) -> egui::Pos2 {
    let row = app.get_by_role_and_label(Role::Row, label).rect();
    let found = painted(app).into_iter().find(|(t, _, rect)| t == text && row.contains(rect.center()));
    found.unwrap_or_else(|| panic!("no {text} in {label}")).2.center()
}

fn show_sql(app: &mut WorkspaceApp) {
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::P);
    app.run_ok();
}

fn checked(app: &mut WorkspaceApp) {
    let still = |a: &WorkspaceApp| said(a, "checking the rows") || said(a, "Checking the rows");
    wait_until(app, "the rows' checks", |a| !still(a));
}

/// Visits by the day and who, a view that shows some of them, and one that adds them up.
const VISITS: &str = "
CREATE TABLE events (id UInt32) ENGINE = MergeTree ORDER BY id;
CREATE TABLE visits (
    day Date,
    user_id UInt64,
    page String,
    price Nullable(Decimal(9, 2)),
    times UInt8 DEFAULT 1,
    until Date DEFAULT '2100-01-01',
    status Enum8('new' = 1)
) ENGINE = MergeTree PARTITION BY toYYYYMM(day) ORDER BY (day, user_id, status) TTL until;
CREATE VIEW recent AS SELECT day, page FROM visits;
CREATE TABLE sums (page String, times UInt64) ENGINE = SummingMergeTree ORDER BY page;
CREATE MATERIALIZED VIEW visits_by_page TO sums AS SELECT page, times FROM visits;
INSERT INTO visits (day, user_id, page, price, status)
    SELECT '2026-12-01', number, 'page ' || toString(number), number, 'new' FROM numbers(10)
";

fn visits() -> Option<(Site, WorkspaceApp)> {
    let site = Site::new(VISITS)?;
    let app = site.window(Theme::Light, 1.0);
    Some((site, app))
}

fn structure_of(app: &mut WorkspaceApp, table: &str) {
    double_click(app, Role::ListBoxOption, table);
    wait_for_structure(app);
    // A table opens as the last one was looked at.
    if app.query_by_role_and_label(Role::Code, "DDL").is_none() {
        flip(app);
    }
    wait_until(app, "its lists", |a| a.query_by_role_and_label(Role::Button, "Add a column").is_some());
}

/// The statements that make or change tables which the server was sent, first to last, but for
/// those of the test itself.
fn sent(site: &Site, since: &str) -> Vec<String> {
    site.run("SYSTEM FLUSH LOGS query_log");
    site.column(&format!(
        "SELECT query FROM system.query_log WHERE current_database = currentDatabase() AND type = 'QueryStart' \
         AND is_initial_query AND query_kind IN ('Create', 'Alter', 'Drop', 'Rename') \
         AND event_time_microseconds > '{since}' ORDER BY event_time_microseconds"
    ))
}

fn now(site: &Site) -> String {
    site.column("SELECT toString(now64(6))").remove(0)
}

/// Each statement the preview shows, as SQL alone.
fn shown(app: &WorkspaceApp) -> Vec<String> {
    let all = app.query_all_by_role(Role::Label).filter_map(|n| n.accesskit_node().value());
    let starts = ["CREATE TABLE", "ALTER TABLE", "RENAME TABLE", "DROP TABLE", "DROP VIEW", "TRUNCATE TABLE"];
    let sql = all.filter(|text| starts.iter().any(|s| text.starts_with(s)));
    sql.map(|text| text.trim_end_matches(';').to_owned()).collect()
}

/// Commit, once the rows have been looked at.
fn commit(app: &mut WorkspaceApp) {
    checked(app);
    editing::save(app);
    wait_until_within(app, "it's committed", Duration::from_secs(60), |a| {
        // It says so in one way or another.
        let failed =
            ["Commit failed", "Nothing was saved", "are saved, and"].map(|text| editing::labels(a, text));
        assert!(failed.iter().all(Vec::is_empty), "{failed:?}");
        staged(a) == 0
    });
}

/// Commits with the preview open, and holds what the server got to what was shown there.
fn commit_as_shown(app: &mut WorkspaceApp, site: &Site) -> Vec<String> {
    show_sql(app);
    checked(app);
    let (since, shown) = (now(site), shown(app));
    assert!(!shown.is_empty());
    commit(app);
    assert_eq!(sent(site, &since), shown);
    shown
}

/// Commit pressed where it can't go, and why.
fn refused(app: &mut WorkspaceApp, why: &str) {
    checked(app);
    editing::save(app);
    let labels = editing::labels(app, "");
    assert!(labels.iter().any(|text| text.contains(why)), "{why} isn't in {labels:#?}");
    show_sql(app);
    assert!(staged(app) > 0);
}

fn columns_of(site: &Site, table: &str) -> Vec<String> {
    site.column(&format!(
        "SELECT name || ' ' || type FROM system.columns WHERE database = currentDatabase() AND table = '{table}' \
         ORDER BY position"
    ))
}

// ---- A new table ------------------------------------------------------------------------

/// It says how it keeps its rows, under Storage, and is made that way.
#[test]
fn a_new_table_is_kept_as_it_s_picked() {
    let Some((site, mut app)) = visits() else { return };
    new_table(&mut app, "bills");
    assert_eq!(keys(&app, "id"), ["SORT"]);
    assert!(said(&app, "generateSnowflakeID()"), "what numbers its id");
    add_column(&mut app, "day", "Date");
    add_column(&mut app, "shop", "LowCardinality(String)");
    add_column(&mut app, "note", "Nullable(String)");
    add_column(&mut app, "total", "Decimal(12, 2)");
    // What allows NULL can't be sorted by, and what isn't a date not split by.
    click(&mut app, Role::ComboBox, "Sort by another column");
    let offers = |app: &WorkspaceApp, what: &str| {
        app.query_all_by_label(what).any(|n| n.accesskit_node().role() == Role::Button)
    };
    assert!(offers(&app, "shop") && offers(&app, "total") && !offers(&app, "note") && !offers(&app, "id"));
    app.key_press(Key::Escape);
    app.run_ok();
    pick(&mut app, "Sort by another column", "day");
    pick(&mut app, "Sort by another column", "shop");
    click(&mut app, Role::Button, "Don't sort by id");
    assert_eq!((keys(&app, "day"), keys(&app, "shop")), (vec!["SORT 1".into()], vec!["SORT 2".into()]));
    assert!(keys(&app, "id").is_empty());
    click(&mut app, Role::ComboBox, "Split by: Nothing");
    assert!(offers(&app, "The day of day") && !offers(&app, "The month of shop"));
    app.key_press(Key::Escape);
    app.run_ok();
    pick(&mut app, "Split by: Nothing", "The month of day");
    assert_eq!(keys(&app, "day"), ["SORT 1", "PARTITION"]);
    assert!(!editing::labels(&app, "Lets you delete a whole month at once.").is_empty());
    pick(&mut app, "Engine: MergeTree", "ReplacingMergeTree keeps the last of the rows that sort the same");
    assert!(!editing::labels(&app, "Of the rows with the same day and shop, it keeps the last.").is_empty());

    let shown = commit_as_shown(&mut app, &site);
    assert_eq!(
        shown,
        [format!(
            "CREATE TABLE `{}`.`bills`\n(\n    `id` UInt64 DEFAULT generateSnowflakeID(),\n    `day` Date,\n    \
             `shop` LowCardinality(String),\n    `note` Nullable(String),\n    `total` Decimal(12, 2)\n)\n\
             ENGINE = ReplacingMergeTree\nPARTITION BY toYYYYMM(`day`)\nORDER BY (`day`, `shop`)",
            site.name()
        )]
    );
    let kept = "SELECT engine || '|' || partition_key || '|' || sorting_key FROM system.tables \
                WHERE database = currentDatabase() AND name = 'bills'";
    assert_eq!(site.column(kept), ["ReplacingMergeTree|toYYYYMM(day)|day, shop"]);
    // Its tab is the table's now, and a row goes in.
    wait_until(&mut app, "the table's rows", |a| a.query_by_role(Role::Grid).is_some());
    assert!(listed(&app, "bills"));
}

/// Sorted by nothing it's still made; an engine that goes by that says what becomes of its rows.
#[test]
fn a_table_sorted_by_nothing_says_what_that_means() {
    let Some((site, mut app)) = visits() else { return };
    new_table(&mut app, "log");
    click(&mut app, Role::Button, "Don't sort by id");
    assert!(
        !editing::labels(&app, "With nothing to sort by, every search goes through all the rows.").is_empty()
    );
    pick(&mut app, "Engine: MergeTree", "SummingMergeTree adds up the rows that sort the same");
    let same = "With nothing under Sorted by, all rows are the same to it: they become one.";
    assert!(!editing::labels(&app, same).is_empty());
    show_sql(&mut app);
    assert_eq!(editing::labels(&app, same).len(), 2, "in the preview too");
    show_sql(&mut app);
    pick(&mut app, "Engine: SummingMergeTree", "MergeTree keeps every row");
    let shown = commit_as_shown(&mut app, &site);
    assert!(shown[0].ends_with("ENGINE = MergeTree\nORDER BY tuple()"), "{shown:?}");
}

/// A column it's sorted by can't be made to allow NULL, nor one it's split by into something else.
#[test]
fn what_a_new_table_is_sorted_by_has_to_fit() {
    let Some((_site, mut app)) = visits() else { return };
    new_table(&mut app, "bills");
    add_column(&mut app, "day", "Date");
    pick(&mut app, "Split by: Nothing", "The day of day");
    click(&mut app, Role::CheckBox, "id allows NULL");
    refused(&mut app, "id allows NULL, and ClickHouse can't sort a table by that.");
    click(&mut app, Role::CheckBox, "id allows NULL");
    retype(&mut app, "day", "String");
    refused(&mut app, "day isn't a date, so the table can't be split by its day.");
    // Taken away, nothing's split by it.
    click(&mut app, Role::Button, "Remove day");
    assert!(app.query_by_role_and_label(Role::ComboBox, "Split by: Nothing").is_some());
    show_sql(&mut app);
    assert!(!shown(&app)[0].contains("PARTITION"), "{:?}", shown(&app));
}

/// A draft nobody has touched closes without a question, and one with a pick in it asks.
#[test]
fn a_new_table_nobody_touched_closes_unasked() {
    let Some((_site, mut app)) = visits() else { return };
    let close = |app: &mut WorkspaceApp| {
        app.key_press_modifiers(Modifiers::COMMAND, Key::W);
        app.run_ok();
    };
    let new = |app: &mut WorkspaceApp| {
        let ctx = app.ctx.clone();
        app.state_mut().workspace.as_mut().unwrap().menu_command(Command::NewTable, &ctx);
        app.run_ok();
    };
    new(&mut app);
    close(&mut app);
    assert!(!said(&app, "Throw away") && staged(&app) == 0);
    new(&mut app);
    pick(&mut app, "Engine: MergeTree", "SummingMergeTree adds up the rows that sort the same");
    close(&mut app);
    assert!(said(&app, "Throw away"));
}

// ---- Columns ----------------------------------------------------------------------------

/// Whether NULL is allowed is in the type: either way of changing it shows in both places.
#[test]
fn null_is_part_of_the_type() {
    let Some((site, mut app)) = visits() else { return };
    structure_of(&mut app, "visits");
    let row = |app: &WorkspaceApp, column: &str| in_row(app, column);
    click(&mut app, Role::CheckBox, "page allows NULL");
    assert!(row(&app, "page").contains("Nullable(String)"), "{}", row(&app, "page"));
    assert!(row(&app, "page").contains("was String"), "{}", row(&app, "page"));
    // Typed back it's as it was.
    retype(&mut app, "page", "String");
    assert_eq!(staged(&app), 0);
    // Typed, it's the same change the switch makes.
    retype(&mut app, "page", "Nullable(String)");
    click(&mut app, Role::CheckBox, "page allows NULL");
    assert_eq!(staged(&app), 0);
    // Another type, and then its NULL.
    retype(&mut app, "times", "UInt32");
    checked(&mut app);
    click(&mut app, Role::CheckBox, "times allows NULL");
    assert_eq!(staged(&app), 1);
    checked(&mut app);
    assert!(row(&app, "times").contains("Nullable(UInt32)"), "{}", row(&app, "times"));
    click(&mut app, Role::CheckBox, "times allows NULL");
    // No list can be missing.
    retype(&mut app, "page", "Array(String)");
    assert!(app.query_by_role_and_label(Role::CheckBox, "page allows NULL").is_none());
    retype(&mut app, "page", "LowCardinality(Nullable(String))");
    let shown = commit_as_shown(&mut app, &site);
    assert_eq!(shown.len(), 1, "{shown:?}");
    let now = columns_of(&site, "visits");
    assert_eq!((&*now[2], &*now[4]), ("page LowCardinality(Nullable(String))", "times UInt32"));
    // What the view adds up is as it was.
    assert_eq!(site.column("SELECT toString(count()) FROM sums"), ["10"]);
}

/// `id` and `ID` are two names to ClickHouse.
#[test]
fn a_name_in_other_letters_is_another_name() {
    let Some((site, mut app)) = visits() else { return };
    structure_of(&mut app, "sums");
    add_column(&mut app, "Page", "Date");
    commit_as_shown(&mut app, &site);
    assert_eq!(columns_of(&site, "sums"), ["page String", "times UInt64", "Page Date"]);
}

/// Several changes are one statement, in words first, with a × for each; what's run is what's
/// shown, and history has it.
#[test]
fn a_table_s_changes_are_one_statement() {
    let Some((site, mut app)) = visits() else { return };
    structure_of(&mut app, "visits");
    click(&mut app, Role::CheckBox, "times allows NULL");
    add_column(&mut app, "country", "LowCardinality(String)");
    click(&mut app, Role::Button, "Add an index");
    pick(&mut app, "Column 1", "country");
    click(&mut app, Role::Button, "Add index");
    show_sql(&mut app);
    checked(&mut app);
    let texts = editing::labels(&app, "");
    for says in [
        "times: takes NULL",
        "column country, LowCardinality(String)",
        "index visits_country_idx on country, set(100)",
        "One statement makes all 3. The server goes through 10 rows for it.",
    ] {
        assert!(texts.iter().any(|t| t == says), "{says} isn't in {texts:#?}");
    }
    assert_eq!(shown(&app).len(), 1);
    // The new column can't go without the index on it: that goes with it.
    show_sql(&mut app);
    let shown = commit_as_shown(&mut app, &site);
    assert_eq!(
        shown[0],
        format!(
            "ALTER TABLE `{}`.`visits`\n  ADD COLUMN `country` LowCardinality(String),\n  \
             MODIFY COLUMN `times` Nullable(UInt8),\n  \
             ADD INDEX `visits_country_idx` `country` TYPE set(100),\n  MATERIALIZE INDEX `visits_country_idx`",
            site.name()
        )
    );
    let default = "SELECT default_expression FROM system.columns WHERE database = currentDatabase() \
                   AND table = 'visits' AND name = 'times'";
    assert_eq!(site.column(default), ["1"], "it isn't said, and stays");
    assert_eq!(editing::kept(&mut app), [format!("{};", shown[0])]);
}

/// What a table is sorted, split or emptied by stays: no switch, no ×, and typing says why.
#[test]
fn what_a_table_is_kept_by_stays() {
    let Some((site, mut app)) = visits() else { return };
    structure_of(&mut app, "visits");
    for column in ["day", "user_id", "status"] {
        assert!(app.query_by_role_and_label(Role::Button, &format!("Drop {column}")).is_none(), "{column}");
        let null = format!("{column} allows NULL");
        assert!(app.query_by_role_and_label(Role::CheckBox, &null).is_none(), "{column}");
    }
    // Its TTL follows it to another name.
    assert!(app.query_by_role_and_label(Role::Button, "Drop until").is_none());
    assert!(app.query_by_role_and_label(Role::Button, "Drop page").is_some());
    app.get_by_role_and_label(Role::Row, "day").focus();
    app.run_ok();
    app.key_press(Key::Enter);
    app.run_ok();
    let why = "visits is sorted and split by day: it can be moved, or get a comment or default, but not be \
               renamed, retyped or deleted.";
    wait_until(&mut app, "why", |a| said(a, why));
    assert_eq!(staged(&app), 0);
    // An enum takes more names all the same.
    let at = cell_at(&app, "status", "Enum8('new' = 1)");
    double_click_at(&mut app, at);
    type_over(&mut app, "Enum8('new' = 1, 'old' = 2)", Key::Enter);
    rename(&mut app, "until", "ends");
    commit_as_shown(&mut app, &site);
    let now = columns_of(&site, "visits");
    assert_eq!((&*now[5], &*now[6]), ("ends Date", "status Enum8('new' = 1, 'old' = 2)"));
    let ttl = "SELECT engine_full FROM system.tables WHERE database = currentDatabase() AND name = 'visits'";
    assert!(site.column(ttl)[0].contains("TTL ends"));
}

/// The pencil of a column whose name and type stay starts at its default, and that of an enum
/// whose name stays at its type.
#[test]
fn a_pencil_goes_past_what_stays() {
    let Some((site, mut app)) = visits() else { return };
    structure_of(&mut app, "visits");
    click(&mut app, Role::Button, "Edit day");
    type_over(&mut app, "today()", Key::Enter);
    click(&mut app, Role::Button, "Edit status");
    type_over(&mut app, "Enum8('new' = 1, 'old' = 2)", Key::Enter);
    assert_eq!(staged(&app), 2);
    // Its check has nothing to say, and leaves no dot of its own.
    checked(&mut app);
    let undo = app.get_by_role_and_label(Role::Button, "Undo the default change of day").accesskit_node();
    assert_eq!(undo.description().as_deref(), Some("was none"));
    assert!(painted(&app).iter().all(|(t, ..)| t != " ·"));
    commit_as_shown(&mut app, &site);
    let default = "SELECT default_expression FROM system.columns WHERE database = currentDatabase() \
                   AND table = 'visits' AND name = 'day'";
    assert_eq!(site.column(default), ["today()"]);
    assert_eq!(columns_of(&site, "visits")[6], "status Enum8('new' = 1, 'old' = 2)");
}

/// A view that would be left empty, or fail, stops a rename before it's made.
#[test]
fn a_column_a_view_needs_keeps_its_name() {
    let Some((_site, mut app)) = visits() else { return };
    structure_of(&mut app, "visits");
    rename(&mut app, "page", "path");
    refused(&mut app, "every insert into visits would fail. Change the view first.");
    app.key_press_modifiers(Modifiers::COMMAND, Key::Z);
    app.run_ok();
    assert_eq!(staged(&app), 0);
    structure_of(&mut app, "sums");
    rename(&mut app, "times", "total");
    refused(&mut app, "The materialized view visits_by_page writes to times by that name.");
}

// ---- Indexes ----------------------------------------------------------------------------

/// A kind is picked by what it's for; only those that are of use on the column are offered.
#[test]
fn an_index_is_picked_by_what_it_s_for() {
    let Some((site, mut app)) = visits() else { return };
    structure_of(&mut app, "visits");
    click(&mut app, Role::Button, "Add an index");
    pick(&mut app, "Column 1", "page");
    assert!(app.query_by_role_and_label(Role::ComboBox, "Kind: A few values").is_some());
    assert!(app.query_by_label("Unique").is_none(), "it has no such index");
    pick(&mut app, "Kind: A few values", "Part of a text text(tokenizer = ngrams(3))");
    assert!(!editing::labels(&app, "Can speed up searches such as page LIKE '%nai%'.").is_empty());
    // It's no use on a number: the first that is takes its place.
    pick(&mut app, "Column 1", "user_id");
    assert!(app.query_by_role_and_label(Role::ComboBox, "Kind: Smallest and largest").is_some());
    pick(&mut app, "Column 1", "page");
    pick(&mut app, "Kind: A few values", "One exact value bloom_filter");
    click(&mut app, Role::Button, "Add index");
    // One that's typed.
    click(&mut app, Role::Button, "Add an index");
    pick(&mut app, "Column 1", "page");
    pick(&mut app, "Kind: A few values", "Another kind");
    assert!(app.get_by_role_and_label(Role::Button, "Add index").accesskit_node().is_disabled());
    click(&mut app, Role::TextInput, "Index kind");
    app.event(Event::Text("ngrambf_v1(3, 1024, 3, 0)".into()));
    app.run_ok();
    click(&mut app, Role::Button, "Add index");
    commit_as_shown(&mut app, &site);
    let made = "SELECT name || ' ' || type_full FROM system.data_skipping_indices \
                WHERE database = currentDatabase() AND table = 'visits' ORDER BY name";
    assert_eq!(
        site.column(made),
        ["visits_page_idx bloom_filter", "visits_page_idx1 ngrambf_v1(3, 1024, 3, 0)"]
    );
    // Opened again it has the kind it is, and another one takes its place under its name.
    wait_until(&mut app, "the indexes", |a| {
        a.query_by_role_and_label(Role::Row, "visits_page_idx").is_some()
    });
    double_click(&mut app, Role::Row, "visits_page_idx");
    pick(&mut app, "Kind: One exact value", "A few values set(100)");
    click(&mut app, Role::Button, "Stage change");
    assert!(
        in_row(&app, "visits_page_idx").contains("was bloom_filter"),
        "{}",
        in_row(&app, "visits_page_idx")
    );
    commit_as_shown(&mut app, &site);
    assert_eq!(site.column(made)[0], "visits_page_idx set(100)");
}

// ---- The table itself -------------------------------------------------------------------

/// Right-clicks a table and picks what to do, waiting for what the dialog reads.
fn dialog(app: &mut WorkspaceApp, table: &str, item: &str) {
    app.get_by_role_and_label(Role::ListBoxOption, table).click_secondary();
    app.run_ok();
    app.get_by_label(item).click();
    app.run_ok();
    wait_until(app, "the dialog's facts", |a| a.query_by_label("WILL RUN").is_some());
}

/// A renamed table's view goes on filling from it, unless that's unticked.
#[test]
fn a_renamed_table_takes_the_view_that_reads_it_along() {
    let Some((site, mut app)) = visits() else { return };
    dialog(&mut app, "visits", "Rename…");
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("page_views".into()));
    app.run_ok();
    let ticked = app.get_by_role_and_label(Role::CheckBox, "Point visits_by_page at the new name");
    assert_eq!(ticked.accesskit_node().toggled(), Some(egui::accesskit::Toggled::True));
    click(&mut app, Role::Button, "Stage rename");
    let shown = commit_as_shown(&mut app, &site);
    let db = site.name();
    assert_eq!(
        shown,
        [
            format!("RENAME TABLE `{db}`.`visits` TO `{db}`.`page_views`"),
            format!(
                "ALTER TABLE `{db}`.`visits_by_page` MODIFY QUERY SELECT page, times FROM {db}.`page_views`"
            ),
        ]
    );
    wait_until(&mut app, "the new name", |a| listed(a, "page_views") && !listed(a, "visits"));
    site.run("INSERT INTO page_views (day, page, status) VALUES ('2026-12-02', 'after', 'new')");
    assert_eq!(site.column("SELECT toString(count()) FROM sums WHERE page = 'after'"), ["1"]);
    // Told of, and not done, when it's unticked.
    dialog(&mut app, "page_views", "Rename…");
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text("visits".into()));
    app.run_ok();
    click(&mut app, Role::CheckBox, "Point visits_by_page at the new name");
    click(&mut app, Role::Button, "Stage rename");
    assert_eq!(commit_as_shown(&mut app, &site).len(), 1);
    site.run("INSERT INTO visits (day, page, status) VALUES ('2026-12-03', 'later', 'new')");
    assert_eq!(site.column("SELECT toString(count()) FROM sums WHERE page = 'later'"), ["0"]);
}

/// A view that reads two tables can follow only one of them in a commit: its query is written with
/// the other's name of before. So the second waits, and follows once the first is made.
#[test]
fn a_view_that_reads_two_tables_follows_them_one_at_a_time() {
    let Some(site) = Site::new(
        "CREATE TABLE events (id UInt32) ENGINE = MergeTree ORDER BY id;
CREATE TABLE a_logins (id UInt32, who UInt32) ORDER BY id;
CREATE TABLE b_users (id UInt32, name String) ORDER BY id;
INSERT INTO b_users VALUES (1, 'ann');
CREATE MATERIALIZED VIEW named ENGINE = MergeTree ORDER BY id AS SELECT a_logins.id AS id, name \
FROM a_logins LEFT JOIN b_users ON b_users.id = a_logins.who",
    ) else {
        return;
    };
    let mut app = site.window(Theme::Light, 1.0);
    let renamed = |app: &mut WorkspaceApp, table: &str, to: &str| {
        dialog(app, table, "Rename…");
        app.key_press_modifiers(Modifiers::COMMAND, Key::A);
        app.event(Event::Text(to.into()));
        app.run_ok();
    };
    renamed(&mut app, "b_users", "people");
    click(&mut app, Role::Button, "Stage rename");
    renamed(&mut app, "a_logins", "visits");
    let waits = "named is to follow b_users to its new name too, and can only follow one table in a commit. \
                 Commit that first.";
    assert_eq!(editing::labels(&app, "named is to follow"), [waits]);
    assert!(app.get_by_role_and_label(Role::Button, "Stage rename").accesskit_node().is_disabled());
    click(&mut app, Role::Button, "Cancel");
    assert_eq!(commit_as_shown(&mut app, &site).len(), 2);
    wait_until(&mut app, "the new name", |a| listed(a, "people") && !listed(a, "b_users"));
    renamed(&mut app, "a_logins", "visits");
    click(&mut app, Role::Button, "Stage rename");
    assert_eq!(commit_as_shown(&mut app, &site).len(), 2);
    site.run("INSERT INTO visits VALUES (7, 1)");
    assert_eq!(site.column("SELECT concat(toString(id), ' ', name) FROM named"), ["7 ann"]);
}

/// A new type goes through every row, and the bar says how many from 10 million on. A new column
/// goes through none.
#[test]
fn a_change_to_a_big_table_says_how_many_rows_it_goes_through() {
    let Some(site) = Site::new(
        "CREATE TABLE events (id UInt32) ENGINE = MergeTree ORDER BY id;
CREATE TABLE big (day UInt8, seen UInt8) ENGINE = MergeTree ORDER BY day;
INSERT INTO big SELECT 1, 1 FROM numbers(10000000);
OPTIMIZE TABLE big FINAL",
    ) else {
        return;
    };
    let mut app = site.window(Theme::Light, 1.0);
    structure_of(&mut app, "big");
    add_column(&mut app, "note", "String");
    checked(&mut app);
    assert!(said(&app, "1 change pending") && !said(&app, "the server goes through"));
    retype(&mut app, "seen", "UInt16");
    checked(&mut app);
    assert!(said(&app, "· the server goes through 10,000,000 rows"));
    commit_as_shown(&mut app, &site);
    assert_eq!(columns_of(&site, "big"), ["day UInt8", "seen UInt16", "note String"]);
}

/// Deleted with its rows, and brought back as the dialog says it can be.
#[test]
fn a_table_is_emptied_deleted_and_brought_back() {
    let Some((site, mut app)) = visits() else { return };
    dialog(&mut app, "visits", "Truncate…");
    click(&mut app, Role::Button, "Stage truncate");
    commit_as_shown(&mut app, &site);
    assert_eq!(site.column("SELECT toString(count()) FROM visits"), ["0"]);
    // A view writes to it: it has to go too.
    dialog(&mut app, "sums", "Delete…");
    assert!(app.get_by_role_and_label(Role::Button, "Stage delete").accesskit_node().is_disabled());
    click(&mut app, Role::CheckBox, "Delete the view visits_by_page too");
    click(&mut app, Role::Button, "Stage delete");
    assert_eq!(commit_as_shown(&mut app, &site).len(), 2);
    wait_until(&mut app, "they're gone", |a| !listed(a, "sums") && !listed(a, "visits_by_page"));
    let back = format!("UNDROP TABLE `{}`.`sums`", site.name());
    site.run(&back);
    assert_eq!(site.column("SELECT toString(count()) FROM sums"), ["10"]);
}

/// Prod asks first, and says what's done to the tables.
#[test]
fn prod_is_asked_what_happens_to_its_tables() {
    let Some(mut site) = Site::new(VISITS) else { return };
    site.config.environment = Environment::Prod;
    let mut app = site.window(Theme::Light, 1.0);
    structure_of(&mut app, "sums");
    add_column(&mut app, "seen", "Date");
    dialog(&mut app, "visits", "Truncate…");
    // On Prod its name's typed out.
    app.get_by_label("Type visits to confirm").focus();
    app.run_ok();
    app.event(Event::Text("visits".into()));
    app.run_ok();
    click(&mut app, Role::Button, "Stage truncate");
    checked(&mut app);
    editing::save(&mut app);
    let asks = "2 changes in 2 tables will be made, changing the structure of sums and emptying visits.\n\n\
                ClickHouse has no transactions. If it fails partway, some changes may already be saved.";
    assert_eq!(editing::labels(&app, "will be made"), [asks]);
    click(&mut app, Role::Button, "Cancel");
    assert_eq!(columns_of(&site, "sums").len(), 2);
}

/// Stop, while the server writes a column anew: it's put back, that's still staged and the rest
/// is saved, and what was run for it is said and in history.
#[test]
fn a_stop_puts_back_what_s_half_done() {
    let Some(site) = Site::new(
        "CREATE TABLE events (id UInt32) ENGINE = MergeTree ORDER BY id;
CREATE TABLE t (id UInt32, s String) ENGINE = MergeTree PARTITION BY intDiv(id, 10) ORDER BY id;
INSERT INTO t SELECT number, toString(number) FROM numbers(160) WHERE number % 10 < 9;
ALTER TABLE t ADD INDEX slowly (length(s) + sleepEachRow(0.05)) TYPE minmax",
    ) else {
        return;
    };
    let mut app = site.window(Theme::Light, 1.0);
    structure_of(&mut app, "t");
    retype(&mut app, "s", "LowCardinality(String)");
    add_column(&mut app, "seen", "Date");
    checked(&mut app);
    editing::save(&mut app);
    wait_until(&mut app, "Stop", |a| a.query_by_role_and_label(Role::Button, "Stop").is_some());
    app.get_by_role_and_label(Role::Button, "Stop").hover();
    let back = format!("ALTER TABLE `{}`.`t` MODIFY COLUMN `s` String", site.name());
    wait_until(&mut app, "what Stop runs", |a| !editing::labels(a, &format!("{back};")).is_empty());
    click(&mut app, Role::Button, "Stop");
    let says = "Stopped. s is String again, and that change is still pending. The other change is saved.";
    wait_until_within(&mut app, "that it's stopped", Duration::from_secs(60), |a| said(a, "Stopped. "));
    assert!(said(&app, says), "{:?}", editing::labels(&app, "Stopped"));
    assert_eq!(staged(&app), 1);
    assert_eq!(columns_of(&site, "t"), ["id UInt32", "s String", "seen Date"]);
    assert_eq!(site.column("SELECT toString(countIf(s = toString(id))) FROM t"), ["144"]);
    let kept = editing::kept(&mut app).remove(0);
    assert!(kept.contains("LowCardinality(String)") && kept.ends_with(&format!("\n{back};")), "{kept}");
}

#[test]
fn render_the_tables() {
    let Some(dir) = render_dir() else { return };
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let Some(site) = Site::new(WEB_STATS) else { return };
        let mut app = site.window(theme, 2.0);
        let save = |app: &mut WorkspaceApp, what: &str| {
            app.run_ok();
            app.render().unwrap().save(dir.join(format!("clickhouse-{what}-{name}.png"))).unwrap();
        };
        new_table(&mut app, "visits");
        save(&mut app, "new-empty");
        add_column(&mut app, "visited_on", "Date");
        add_column(&mut app, "country", "LowCardinality(String)");
        add_column(&mut app, "price", "Decimal(12, 2)");
        pick(&mut app, "Sort by another column", "visited_on");
        pick(&mut app, "Split by: Nothing", "The month of visited_on");
        save(&mut app, "new");
        pick(
            &mut app,
            "Engine: MergeTree",
            "ReplacingMergeTree keeps the last of the rows that sort the same",
        );
        save(&mut app, "new-replacing");
        app.get_by_role_and_label(Role::ComboBox, "Engine: ReplacingMergeTree").click();
        save(&mut app, "new-engines");
        app.key_press(Key::Escape);
        app.run_ok();
        click(&mut app, Role::Button, "Add an index");
        pick(&mut app, "Column 1", "country");
        save(&mut app, "new-index");

        let mut app = site.window(theme, 2.0);
        double_click(&mut app, Role::ListBoxOption, "events");
        wait_for_structure(&mut app);
        to_structure(&mut app);
        click(&mut app, Role::Button, "Add an index");
        pick(&mut app, "Column 1", "price");
        app.get_by_role_and_label(Role::ComboBox, "Kind: Smallest and largest").click();
        save(&mut app, "index-kinds");
        app.key_press(Key::Escape);
        app.run_ok();
        wait_until_within(&mut app, "the menu's gone", Duration::from_secs(5), |a| !said(a, "Another kind"));
        pick(&mut app, "Kind: Smallest and largest", "Another kind");
        save(&mut app, "index-another");
        click(&mut app, Role::Button, "Cancel");
        click(&mut app, Role::CheckBox, "country allows NULL");
        save(&mut app, "null");
        rename(&mut app, "price", "paid");
        add_column(&mut app, "referrer", "String");
        click(&mut app, Role::Button, "Drop action");
        show_sql(&mut app);
        checked(&mut app);
        save(&mut app, "preview-blocked");
        click(&mut app, Role::Button, "Keep action");
        show_sql(&mut app);
        click(&mut app, Role::Button, "Add an index");
        pick(&mut app, "Column 1", "country");
        click(&mut app, Role::Button, "Add index");
        app.get_by_role_and_label(Role::Row, "event_date").scroll_to_me();
        checked(&mut app);
        save(&mut app, "staged");
        show_sql(&mut app);
        save(&mut app, "preview");
        app.key_press_modifiers(Modifiers::COMMAND, Key::S);
        wait_until_within(&mut app, "it's committed", Duration::from_secs(60), |a| staged(a) == 0);
        wait_for_structure(&mut app);
        save(&mut app, "committed");
        for (table, item, what) in [
            ("events", "Rename…", "rename"),
            ("events", "Truncate…", "truncate"),
            ("events", "Delete…", "delete"),
            ("sessions", "Delete…", "delete-plain"),
            ("country_names", "Rename…", "rename-kept"),
        ] {
            app.get_by_role_and_label(Role::ListBoxOption, table).click_secondary();
            app.run_ok();
            app.get_by_label(item).click();
            app.run_ok();
            wait_until(&mut app, "the dialog's facts", |a| a.query_by_label("WILL RUN").is_some());
            if item == "Rename…" {
                app.key_press_modifiers(Modifiers::COMMAND, Key::A);
                app.event(Event::Text("visits".into()));
            }
            save(&mut app, what);
            click(&mut app, Role::Button, "Cancel");
        }
    }
}
