//! ClickHouse in the app (design/clickhouse.html): its form, its lists and Structure, a query tab,
//! in clickhouse/editing.rs what's changed in the grid, and in clickhouse/tables.rs how tables are
//! made and changed. What the database layer does is in tests/every_database.rs and beside the
//! driver.
//!
//! Set `OTTOSQL_TEST_CLICKHOUSE=user:password@host:port/database` and `OTTOSQL_TEST_WRITE=1` for
//! those that need a server: each makes a database of its own there, and drops it.
//! tests/clickhouse_oldest.rs runs them all again on the oldest version OttoSQL works with.
//! Set `OTTOSQL_RENDER_DIR=/some/dir` as well to write PNGs.

mod common;
#[path = "clickhouse/editing.rs"]
mod editing;
#[path = "clickhouse/tables.rs"]
mod tables;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use common::importing::*;
use common::*;
use egui::{Event, Key, Modifiers, Role, Theme};
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::db::{self, query};
use ottosql::last_session::{SavedTab, TableView};
use ottosql::library::Library;
use ottosql::menu::Command;
use ottosql::model::{ConnectionConfig, Driver, Environment, HttpTls};

/// Whether these are the tests on the oldest version, as tests/clickhouse_oldest.rs has them.
fn on_the_oldest() -> bool {
    env!("CARGO_CRATE_NAME") == "clickhouse_oldest"
}

/// Where the pictures go. They're of the newest version: the oldest's would have the same names.
fn render_dir() -> Option<PathBuf> {
    common::render_dir().filter(|_| !on_the_oldest())
}

/// What a site keeps of its visitors, as ClickHouse's people do: a table in months that old rows
/// leave, one summed up as rows come in, a view of each kind, and a dictionary.
const WEB_STATS: &str = "
CREATE TABLE events (
    event_date Date,
    user_id UInt64,
    action LowCardinality(String),
    country String,
    price Decimal(9, 2) DEFAULT 0,
    seen_at DateTime DEFAULT now(),
    INDEX by_action action TYPE set(100) GRANULARITY 4
) ENGINE = MergeTree PARTITION BY toYYYYMM(event_date) ORDER BY (event_date, user_id)
TTL event_date + INTERVAL 13 MONTH;
CREATE TABLE users (id UInt64, name String, email Nullable(String), CONSTRAINT named CHECK name != '')
    ENGINE = ReplacingMergeTree ORDER BY id;
CREATE TABLE sessions (started DateTime, user_id UInt64) ENGINE = MergeTree
    ORDER BY (toDate(started), user_id);
CREATE TABLE daily_totals (day Date, views UInt64) ENGINE = SummingMergeTree ORDER BY day;
CREATE VIEW active_users AS SELECT DISTINCT user_id FROM events;
CREATE MATERIALIZED VIEW events_by_hour ENGINE = SummingMergeTree ORDER BY hour
    AS SELECT toStartOfHour(seen_at) AS hour, count() AS events FROM events GROUP BY hour;
CREATE TABLE country_names (code String, name String) ENGINE = MergeTree ORDER BY code;
INSERT INTO country_names VALUES ('DE', 'Germany'), ('IN', 'India'), ('US', 'United States');
INSERT INTO events (event_date, user_id, action, country, price, seen_at)
    SELECT today() - 10 - intDiv(number, 500), 1042 + intDiv(number, 4),
        ['view', 'view', 'cart', 'buy', 'search'][number % 5 + 1], ['DE', 'IN', 'US', 'BR'][number % 4 + 1],
        (number % 5 = 2) * 24.9, toDateTime(today() - 10 - intDiv(number, 500)) + number * 7
    FROM numbers(1500);
INSERT INTO users SELECT 1042 + number, 'User ' || toString(number), NULL FROM numbers(40);
INSERT INTO sessions SELECT now() - number * 60, 1042 + number FROM numbers(40);
";

/// A database of a test's own on the test server, dropped with it.
struct Site {
    config: ConnectionConfig,
    password: String,
}

/// The first column of what `sql` gives.
fn column(config: &ConnectionConfig, password: &str, sql: &str) -> Vec<String> {
    let (config, password, sql) = (config.clone(), password.to_owned(), sql.to_owned());
    block_on(async move {
        let (session, _) = db::open(&config, Some(password)).await.unwrap();
        let mut console = session.console().await.unwrap();
        let got = query::run(&mut console, &sql, None).await.unwrap_or_else(|f| panic!("{sql}: {f:?}"));
        drop(console);
        session.close().await;
        got.rows.iter().map(|row| row[0].as_deref().unwrap_or("NULL").to_owned()).collect()
    })
}

/// Runs each statement of `sql` on the database `config` names.
fn on_server(config: &ConnectionConfig, password: &str, sql: &str) {
    try_on_server(config, password, sql).unwrap_or_else(|why| panic!("{why}"));
}

fn try_on_server(config: &ConnectionConfig, password: &str, sql: &str) -> Result<(), String> {
    let (config, password, sql) = (config.clone(), password.to_owned(), sql.to_owned());
    block_on(async move {
        let (session, _) = db::open(&config, Some(password)).await.map_err(|f| format!("{f:?}"))?;
        let mut console = session.console().await.map_err(|f| format!("{f:?}"))?;
        for statement in sql.split(";\n").map(str::trim).filter(|s| !s.is_empty()) {
            query::run(&mut console, statement, None).await.map_err(|f| format!("{statement}: {f:?}"))?;
        }
        drop(console);
        session.close().await;
        Ok(())
    })
}

impl Site {
    /// `None` when there's no server to test on.
    fn new(sql: &str) -> Option<Site> {
        static MADE: AtomicU32 = AtomicU32::new(0);
        if std::env::var("OTTOSQL_TEST_WRITE").as_deref() != Ok("1") {
            eprintln!("OTTOSQL_TEST_WRITE not set; skipping");
            return None;
        }
        let oldest = on_the_oldest();
        let var = if oldest { "OTTOSQL_TEST_CLICKHOUSE_OLDEST" } else { "OTTOSQL_TEST_CLICKHOUSE" };
        let Some((mut config, password)) = config_from_env(var, Driver::Clickhouse) else {
            eprintln!("{var} not set; skipping");
            return None;
        };
        let name = format!("web_{}_{}", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed));
        on_server(&config, &password, &format!("CREATE DATABASE {name}"));
        config.server.database = name.clone();
        config.name = "web stats".into();
        config.environment = Environment::Dev;
        let site = Site { config, password };
        site.run(sql);
        // Its source is read as whoever the tests are.
        let (user, password) = (&site.config.server.user, &site.password);
        if sql.contains("country_names") {
            site.run(&format!(
                "CREATE DICTIONARY countries (code String, name String DEFAULT '?') PRIMARY KEY code \
                 SOURCE(CLICKHOUSE(TABLE 'country_names' DB '{name}' USER '{user}' PASSWORD '{password}')) \
                 LAYOUT(COMPLEX_KEY_HASHED()) LIFETIME(300)"
            ));
        }
        Some(site)
    }

    fn run(&self, sql: &str) {
        on_server(&self.config, &self.password, sql);
    }

    /// The first column of what `sql` gives.
    fn column(&self, sql: &str) -> Vec<String> {
        column(&self.config, &self.password, sql)
    }

    fn name(&self) -> &str {
        &self.config.server.database
    }

    fn window(&self, theme: Theme, scale: f32) -> WorkspaceApp {
        let size = egui::vec2(1280.0, 800.0);
        let mut app = workspace_with(self.config.clone(), Some(self.password.clone()), theme, scale, size);
        wait_until(&mut app, "the tables list", |a| listed(a, "events"));
        app
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        // The dictionary first, as it reads another of the tables.
        let name = self.name();
        let gone = format!("DROP DICTIONARY IF EXISTS {name}.countries;\nDROP DATABASE IF EXISTS {name}");
        let at = ConnectionConfig { server: self.config.server.clone(), ..self.config.clone() };
        // It can't be while something's still being made in it, by a test that failed halfway.
        let mut tries = (0..20).map(|_| {
            let gone = try_on_server(&at, &self.password, &gone);
            if gone.is_err() {
                std::thread::sleep(Duration::from_millis(250));
            }
            gone
        });
        if !tries.any(|gone| gone.is_ok()) {
            eprintln!("{name} is still on the server");
            assert!(std::thread::panicking(), "{name} couldn't be dropped");
        }
    }
}

fn web_stats() -> Option<(Site, WorkspaceApp)> {
    let site = Site::new(WEB_STATS)?;
    let app = site.window(Theme::Light, 1.0);
    Some((site, app))
}

fn listed<S>(app: &egui_kittest::Harness<'_, S>, table: &str) -> bool {
    app.query_by_role_and_label(Role::ListBoxOption, table).is_some()
}

fn said<S>(app: &egui_kittest::Harness<'_, S>, text: &str) -> bool {
    painted(app).iter().any(|(t, ..)| t.contains(text))
}

/// Opens a table and gives its grid focus, its structure read too.
fn open(app: &mut WorkspaceApp, table: &str) {
    double_click(app, Role::ListBoxOption, table);
    wait_until(app, "the grid", |a| {
        let s = a.state().stats();
        a.query_by_role(Role::Grid).is_some() && s.cache.rows > 0 && s.cache.loading == 0
    });
    wait_for_structure(app);
    app.get_by_role(Role::Grid).focus();
    app.run_ok();
}

fn click_at(app: &mut WorkspaceApp, pos: egui::Pos2) {
    for pressed in [true, false] {
        let (button, modifiers) = (egui::PointerButton::Primary, Modifiers::NONE);
        app.event(Event::PointerButton { pos, button, pressed, modifiers });
    }
    app.run_ok();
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

fn flip(app: &mut WorkspaceApp) {
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::D);
    app.run_ok();
}

fn to_structure(app: &mut WorkspaceApp) {
    flip(app);
    wait_until(app, "the structure", |a| said(a, "COLUMNS"));
}

/// The names under each heading of the list, in the order they're drawn.
fn lists(app: &WorkspaceApp) -> Vec<String> {
    let mut rows: Vec<(f32, String)> = app
        .query_all_by_role(Role::ListBoxOption)
        .map(|row| (row.rect().top(), row.accesskit_node().label().unwrap_or_default()))
        .chain(
            painted(app)
                .into_iter()
                .filter(|(text, ..)| text.chars().all(|c| c.is_uppercase() || " ·0123456789".contains(c)))
                .filter(|(text, _, rect)| rect.left() < 200.0 && text.contains('·'))
                .map(|(text, _, rect)| (rect.top(), text)),
        )
        .collect();
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    rows.into_iter().map(|(_, name)| name).collect()
}

fn has(app: &WorkspaceApp, role: Role, label: &str) -> bool {
    app.query_by_role_and_label(role, label).is_some()
}

fn staged(app: &WorkspaceApp) -> usize {
    app.state().workspace.as_ref().unwrap().staged_edits()
}

fn press(app: &mut WorkspaceApp, command: Command) {
    app.event(ottosql::menu::key_press(command.shortcut().unwrap()));
    app.run_ok();
}

// ---- The form ---------------------------------------------------------------------

/// The form, on a new connection to ClickHouse.
fn new_connection(fx: &Fixture) -> App {
    let mut app = fx.harness(Theme::Light);
    pick_driver(&mut app, "ClickHouse");
    app
}

fn pick_driver(app: &mut App, label: &str) {
    app.get_by_label("Driver").click();
    app.run_ok();
    app.get_by_label(label).click();
    app.run_ok();
}

/// Picks one of the dropdown `label`'s.
fn choose(app: &mut App, label: &str, option: &str) {
    app.get_by_role_and_label(Role::ComboBox, label).click();
    app.run_ok();
    app.get_by_role_and_label(Role::Button, option).click();
    app.run_ok();
}

fn click(app: &mut App, label: &str) {
    app.get_by_label(label).click();
    app.run_ok();
}

fn value(app: &App, label: &str) -> String {
    app.get_by_label(label).value().unwrap_or_default()
}

const OPEN_PASSWORD: &str = "Without TLS, your password can be read on its way to this server.";

#[test]
fn the_form_asks_for_what_clickhouse_needs() {
    let fx = Fixture::new();
    let mut app = new_connection(&fx);
    let filled = ["Driver", "Host", "Port", "User", "Database", "TLS"].map(|label| value(&app, label));
    assert_eq!(filled, ["ClickHouse", "localhost", "8123", "", "", "Off"]);
    assert_eq!(painted(&app).iter().filter(|(text, ..)| text == "default").count(), 2, "User and Database");
    assert!(app.query_by_label("Connect over SSH").is_some());
    assert!(!said(&app, OPEN_PASSWORD), "it's this computer");
    // Either way round, the port goes with TLS, and one that's their own stays.
    choose(&mut app, "TLS", "On");
    assert_eq!(value(&app, "Port"), "8443");
    choose(&mut app, "TLS", "On, certificate not checked");
    assert_eq!(value(&app, "Port"), "8443");
    choose(&mut app, "TLS", "Off");
    assert_eq!(value(&app, "Port"), "8123");
    set_text(&mut app, "Port", "8443");
    assert_eq!(value(&app, "TLS"), "On");
    set_text(&mut app, "Port", "18123");
    choose(&mut app, "TLS", "Off");
    assert_eq!(value(&app, "Port"), "18123");
    // Another database has its own again.
    pick_driver(&mut app, "PostgreSQL");
    pick_driver(&mut app, "ClickHouse");
    assert!(app.query_by_label("TLS").is_some());
}

/// It's said beside TLS, what it says turns that on, and it's gone wherever it isn't so.
#[test]
fn a_password_sent_in_the_open_is_warned_of() {
    let fx = Fixture::new();
    let mut app = new_connection(&fx);
    set_text(&mut app, "Host", "clickhouse.internal");
    assert!(said(&app, OPEN_PASSWORD));
    let at = |app: &App, text: &str| painted(app).into_iter().find(|(t, ..)| t == text).unwrap().2.center().y;
    assert!(at(&app, "TLS") < at(&app, OPEN_PASSWORD) && at(&app, OPEN_PASSWORD) < at(&app, "ENVIRONMENT"));
    click(&mut app, "Turn TLS on");
    assert!(!said(&app, OPEN_PASSWORD));
    assert_eq!((value(&app, "TLS"), value(&app, "Port")), ("On".into(), "8443".into()));
    choose(&mut app, "TLS", "Off");
    assert!(said(&app, OPEN_PASSWORD));
    // It's hidden on its way over SSH.
    click(&mut app, "Connect over SSH");
    assert!(!said(&app, OPEN_PASSWORD));
    click(&mut app, "Connect over SSH");
    assert!(said(&app, OPEN_PASSWORD));
    for here in ["127.0.0.1", "localhost", ""] {
        set_text(&mut app, "Host", here);
        assert!(!said(&app, OPEN_PASSWORD), "{here:?}");
    }
    // It's a warning: the connection's saved, and can be made, as it is.
    set_text(&mut app, "Host", "clickhouse.internal");
    click(&mut app, "Save");
    let (library, _) = Library::load(fx.library_path());
    let [saved] = library.connections() else { panic!("one") };
    assert_eq!((saved.driver, saved.server.http_tls), (Driver::Clickhouse, HttpTls::Off));
    // A server of ClickHouse's own takes nothing without TLS.
    set_text(&mut app, "Host", "abc123.eu-west-1.aws.clickhouse.cloud");
    assert_eq!((value(&app, "TLS"), value(&app, "Port")), ("On".into(), "8443".into()));
}

/// The port its own programs use, which most of what's written about it has, isn't this one.
#[test]
fn the_port_of_its_own_programs_is_one_click_from_the_right_one() {
    let fx = Fixture::new();
    let mut app = new_connection(&fx);
    let note = "OttoSQL uses 8123, or 8443 with TLS.";
    assert!(!said(&app, note));
    set_text(&mut app, "Port", "9000");
    assert!(said(&app, note));
    click(&mut app, "Use 8123");
    assert_eq!(value(&app, "Port"), "8123");
    assert!(!said(&app, note));
    choose(&mut app, "TLS", "On");
    set_text(&mut app, "Port", "9440");
    click(&mut app, "Use 8443");
    assert_eq!((value(&app, "TLS"), value(&app, "Port")), ("On".into(), "8443".into()));
}

/// Typed in, tested, connected, and there again at the next launch with the tab it had.
#[test]
fn a_new_connection_connects_and_comes_back() {
    let Some(site) = Site::new(WEB_STATS) else { return };
    let fx = Fixture::new();
    let mut app = fx.reopening();
    pick_driver(&mut app, "ClickHouse");
    let server = &site.config.server;
    set_text(&mut app, "Port", &server.port.to_string());
    set_text(&mut app, "User", &server.user);
    set_text(&mut app, "Password", "not this");
    set_text(&mut app, "Database", site.name());
    click(&mut app, "Test connection");
    wait_until(&mut app, "why not", |a| said(a, "Authentication failed"));
    set_text(&mut app, "Password", &site.password);
    click(&mut app, "Test connection");
    wait_until(&mut app, "what it is", |a| said(a, "Connected · ClickHouse 26."));
    click(&mut app, "Connect");
    wait_until(&mut app, "the workspace", |a| a.state().window_count() == 1 && listed(a, "events"));
    assert!(listed(&app, "countries"));
    let saved = std::fs::read_to_string(fx.library_path()).unwrap();
    assert!(!saved.contains(&site.password), "the password is kept apart");
    double_click(&mut app, Role::ListBoxOption, "users");
    wait_until(&mut app, "its rows", |a| said(a, "User 3"));
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::D);
    app.run_ok();
    wait_until(&mut app, "its structure", |a| said(a, "ReplacingMergeTree"));
    // Its rows, which were shown first, may have been saved already.
    let on_structure = |tab: &SavedTab| matches!(tab, SavedTab::Table { view: TableView::Structure, .. });
    wait_until(&mut app, "saved", |_| {
        fx.saved_windows().windows.iter().any(|w| w.tabs.iter().any(on_structure))
    });
    drop(app);
    let mut app = fx.reopening();
    wait_until(&mut app, "its structure again", |a| a.state().window_count() == 1 && said(a, "STORAGE"));
    drop(app);
}

/// ClickHouse Cloud's page gives an address and no user: it's all that's needed to fill in the rest.
#[test]
fn an_address_pasted_fills_the_form_in() {
    let fx = Fixture::new();
    let mut app = fx.harness(Theme::Light);
    click(&mut app, "Paste URL");
    app.event(Event::Paste("https://abc123.eu-west-1.aws.clickhouse.cloud:8443".into()));
    app.run_ok();
    let boxes = ["Driver", "Host", "Port", "TLS"].map(|label| value(&app, label));
    assert_eq!(boxes, ["ClickHouse", "abc123.eu-west-1.aws.clickhouse.cloud", "8443", "On"]);
    assert!(said(&app, "Filled in from the URL"));
    click(&mut app, "Undo");
    assert_eq!(value(&app, "Driver"), "PostgreSQL");
    // Its own programs' URL has the port those use.
    click(&mut app, "Paste URL");
    app.event(Event::Paste("clickhouse://analyst:kP4wXq7LmZ@clickhouse.internal:9000/web".into()));
    app.run_ok();
    let boxes = ["Host", "Port", "User", "Database", "TLS"].map(|label| value(&app, label));
    assert_eq!(boxes, ["clickhouse.internal", "8123", "analyst", "web", "Off"]);
    assert!(said(&app, "Another port: ClickHouse's own programs use 9000. OttoSQL uses 8123."));
    assert!(said(&app, OPEN_PASSWORD));
    assert!(!said(&app, "kP4wXq7LmZ"));
}

#[test]
fn render_the_form() {
    let Some(dir) = render_dir() else { return };
    let fx = Fixture::new();
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let mut app = fx.harness_with(theme, egui::os::OperatingSystem::Mac, 2.0);
        app.set_size(egui::vec2(1200.0, 800.0));
        app.run_ok();
        let save = |app: &mut App, what: &str| {
            app.render().unwrap().save(dir.join(format!("clickhouse-form-{what}-{name}.png"))).unwrap();
        };
        pick_driver(&mut app, "ClickHouse");
        save(&mut app, "new");
        set_text(&mut app, "Host", "clickhouse.internal");
        set_text(&mut app, "Port", "9000");
        set_text(&mut app, "User", "analyst");
        save(&mut app, "warns");
        app.get_by_role_and_label(Role::ComboBox, "TLS").click();
        app.run_ok();
        save(&mut app, "tls");
    }
}

// ---- The list ---------------------------------------------------------------------

/// Its tables, then its views of both kinds, then its dictionaries, and none of the tables the
/// server makes for itself behind a materialized view.
#[test]
fn tables_views_and_dictionaries_are_listed_apart() {
    let Some((_site, mut app)) = web_stats() else { return };
    assert_eq!(
        lists(&app),
        [
            "TABLES · 5",
            "country_names",
            "daily_totals",
            "events",
            "sessions",
            "users",
            "VIEWS · 2",
            "active_users",
            "events_by_hour",
            "DICTIONARIES · 1",
            "countries"
        ]
    );
    // It folds and is filtered as the others are.
    app.get_by_role_and_label(Role::Button, "Dictionaries · 1").click();
    app.run_ok();
    assert!(!listed(&app, "countries") && listed(&app, "active_users"));
    app.get_by_role_and_label(Role::Button, "Dictionaries · 1").click();
    app.run_ok();
    type_into(&mut app, "Filter tables and views", "count");
    assert_eq!(lists(&app), ["TABLES · 1 OF 5", "country_names", "DICTIONARIES · 1 OF 1", "countries"]);
}

/// A dictionary is read as a table is, and offers nothing that would change one.
#[test]
fn a_dictionary_opens_as_what_it_is() {
    let Some((_site, mut app)) = web_stats() else { return };
    app.get_by_role_and_label(Role::ListBoxOption, "countries").click_secondary();
    app.run_ok();
    assert!(app.query_by_label("Export…").is_some());
    for gone in ["Import into…", "Rename…", "Truncate…", "Delete…"] {
        assert!(app.query_by_label(gone).is_none(), "{gone}");
    }
    app.key_press(Key::Escape);
    app.run_ok();
    open(&mut app, "countries");
    // How many there are is asked apart from the rows.
    wait_until(&mut app, "how many rows", |a| said(a, "dictionary · 3 rows"));
    assert!(said(&app, "Germany"));
    to_structure(&mut app);
    assert!(said(&app, "countries · 2 columns · dictionary"));
    for gone in ["STORAGE", "INDEXES", "CHECKS", "TRIGGERS", "FOREIGN KEYS", "REFERENCED BY"] {
        assert!(!said(&app, gone), "{gone}");
    }
    // It takes no changes: its SQL is all there is to it.
    assert_eq!(changes_offered(&app), Vec::<String>::new());
    let menus = app.state().workspace.as_ref().unwrap().menu_state(&app.ctx);
    use Command::*;
    for command in [AddColumn, AddIndex, AddCheck, RenameTable, TruncateTable, DeleteTable] {
        assert!(!menus.is_lit(command), "{command:?}");
    }
    app.get_by_role_and_label(Role::ListBoxOption, "countries").click_secondary();
    app.run_ok();
    assert!(app.query_by_label("Export…").is_some());
    for gone in ["Import into…", "Rename…", "Truncate…", "Delete…"] {
        assert!(app.query_by_label(gone).is_none(), "{gone}");
    }
}

// ---- Structure --------------------------------------------------------------------

/// The marks in the Key column, by the name in their row.
fn keys(app: &WorkspaceApp, column: &str) -> Vec<String> {
    let drawn = painted(app);
    let row = app.get_by_role_and_label(Role::Row, column).rect();
    let marks = ["SORT", "PARTITION", "PK", "INDEX", "UNIQUE", "CHECK", "FK"];
    drawn
        .into_iter()
        .filter(|(text, _, rect)| {
            row.contains(rect.center())
                && marks.contains(&text.trim_end_matches(|c: char| " 0123456789".contains(c)))
        })
        .map(|(text, ..)| text)
        .collect()
}

#[test]
fn structure_says_how_the_rows_are_kept() {
    let Some((_site, mut app)) = web_stats() else { return };
    open(&mut app, "events");
    to_structure(&mut app);
    // Its key is the order of its rows, and says so.
    assert_eq!(keys(&app, "event_date"), ["SORT 1", "PARTITION"]);
    assert_eq!(keys(&app, "user_id"), ["SORT 2"]);
    assert_eq!(keys(&app, "action"), ["INDEX"]);
    assert!(keys(&app, "country").is_empty());
    for fact in [
        "Engine: MergeTree",
        "Sorted by: event_date, user_id",
        "Split by: toYYYYMM(event_date)",
        "Rows deleted at: event_date + toIntervalMonth(13)",
    ] {
        assert!(has(&app, Role::Row, fact), "{fact}");
    }
    assert!(said(&app, "Two rows can have the same sorting key: ClickHouse doesn't keep it unique."));
    // The parts it can have, in the mockup's order, and none it can't.
    let at = |text: &str| painted(&app).into_iter().find(|(t, ..)| t == text).map(|(.., rect)| rect.top());
    let tops = ["COLUMNS", "STORAGE", "INDEXES", "CHECKS"].map(|t| at(t).unwrap_or_else(|| panic!("{t}")));
    assert!(tops.is_sorted(), "{tops:?}");
    for gone in ["TRIGGERS", "FOREIGN KEYS", "REFERENCED BY"] {
        assert_eq!(at(gone), None, "{gone}");
    }
    assert!(said(&app, "set(100)") && !said(&app, "Method"));
    assert!(said(&app, "events · 6 columns · 1 index · 0 checks"));
    // What it's sorted and split by has to stay (CHG-13).
    assert_eq!(
        changes_offered(&app),
        [
            "Add a column",
            "Edit event_date",
            "Edit user_id",
            "Edit action",
            "Drop action",
            "Edit country",
            "Drop country",
            "Edit price",
            "Drop price",
            "Edit seen_at",
            "Drop seen_at",
            "Add an index",
            "Edit by_action",
            "Drop by_action",
            "Add a check"
        ]
    );
}

/// The buttons that change what's in Structure.
fn changes_offered(app: &WorkspaceApp) -> Vec<String> {
    app.query_all_by_role(Role::Button)
        .filter_map(|b| b.accesskit_node().label())
        .filter(|l| ["Add ", "Drop ", "Edit ", "Change "].iter().any(|s| l.starts_with(s)))
        .collect()
}

/// A key that's worked out from a column isn't the column's own order, but the one after it is
/// still the second; a lone one has no number; and a view that keeps its rows says how.
#[test]
fn a_sorting_key_is_marked_only_where_it_s_the_column() {
    let Some((_site, mut app)) = web_stats() else { return };
    open(&mut app, "sessions");
    to_structure(&mut app);
    assert!(keys(&app, "started").is_empty());
    assert_eq!(keys(&app, "user_id"), ["SORT 2"]);
    assert!(has(&app, Role::Row, "Sorted by: toDate(started), user_id"));
    open_structure(&mut app, "users");
    assert_eq!(keys(&app, "id"), ["SORT"]);
    assert!(has(&app, Role::Row, "Engine: ReplacingMergeTree"));
    assert!(said(&app, "users · 3 columns · 0 indexes · 1 check"));
    open_structure(&mut app, "events_by_hour");
    assert_eq!(keys(&app, "hour"), ["SORT"]);
    assert!(has(&app, Role::Row, "Engine: SummingMergeTree"));
    assert!(!said(&app, "Views have no indexes or keys of their own."));
    // One that only reads has nothing to keep.
    open_structure(&mut app, "active_users");
    assert!(!said(&app, "STORAGE"));
}

/// Opens a table while another's structure is in front, which its tab then shows too.
fn open_structure(app: &mut WorkspaceApp, table: &str) {
    double_click(app, Role::ListBoxOption, table);
    wait_for_structure(app);
    app.run_ok();
}

/// As tabs, Storage is one of them.
#[test]
fn storage_is_a_tab_where_the_parts_are_tabs() {
    let Some((_site, mut app)) = web_stats() else { return };
    open(&mut app, "events");
    to_structure(&mut app);
    app.get_by_label("Tabs").click();
    app.run_ok();
    let tabs: Vec<_> = app
        .query_all_by_role(Role::Tab)
        .filter_map(|t| t.accesskit_node().label())
        .filter(|l| !l.starts_with("events"))
        .collect();
    assert_eq!(tabs, ["Columns", "Storage", "Indexes", "Checks"]);
    assert!(!has(&app, Role::Row, "Engine: MergeTree"));
    app.get_by_role_and_label(Role::Tab, "Storage").click();
    app.run_ok();
    assert!(has(&app, Role::Row, "Engine: MergeTree"));
    assert!(!has(&app, Role::Row, "country"));
    app.get_by_role_and_label(Role::Tab, "Checks").click();
    app.run_ok();
    assert!(said(&app, "No checks on this table."));
}

/// It has no keys that point at another table's rows, so nothing offers to show them.
#[test]
fn there_are_no_relations_anywhere() {
    let Some((_site, mut app)) = web_stats() else { return };
    let menus = |app: &WorkspaceApp| app.state().workspace.as_ref().unwrap().menu_state(&app.ctx);
    app.get_by_role_and_label(Role::ListBoxOption, "events").click_secondary();
    app.run_ok();
    app.get_by_label("Open").click();
    app.run_ok();
    assert!(has(&app, Role::Button, "Structure") && app.query_by_label("Relations").is_none());
    app.key_press(Key::Escape);
    app.run_ok();
    app.key_press(Key::Escape);
    app.run_ok();
    open(&mut app, "events");
    assert!(app.query_by_label("Relations").is_none());
    for shown in ["COLUMNS", "2026-", "COLUMNS"] {
        assert!(menus(&app).is_lit(Command::Flip));
        flip(&mut app);
        wait_until(&mut app, shown, |a| said(a, shown));
        assert!(!said(&app, "Relations"));
    }
}

// ---- Rows -------------------------------------------------------------------------

/// Rows come by the page, in the order they're kept in, are sorted and filtered by the server,
/// and every one of them once.
#[test]
fn rows_are_paged_sorted_and_filtered() {
    let Some((site, mut app)) = web_stats() else { return };
    site.run("INSERT INTO events (event_date, user_id, action, country) VALUES (today(), 7, 'gift', 'KE')");
    open(&mut app, "events");
    assert!(said(&app, "events · rows 1–1,000 of 1,501"));
    press(&mut app, Command::NextPage);
    wait_until(&mut app, "the second page", |a| said(a, "rows 1,001–1,501 of 1,501"));
    // By a value of a row, from its menu.
    press(&mut app, Command::PreviousPage);
    wait_until(&mut app, "the first page", |a| said(a, "rows 1–1,000 of 1,501"));
    press(&mut app, Command::Filters);
    app.get_by_role_and_label(Role::TextInput, "WHERE").focus();
    app.run_ok();
    app.event(Event::Text("action = 'gift'".into()));
    app.run_ok();
    app.key_press(Key::Enter);
    wait_until(&mut app, "the one row", |a| said(a, "1 of 1,501 rows match") && said(a, "KE"));
}

/// The menu bar greys what can't be done here, and leaves the rest.
#[test]
fn the_menu_bar_has_only_what_can_be_done() {
    let Some((_site, mut app)) = web_stats() else { return };
    open(&mut app, "users");
    app.key_press(Key::ArrowDown);
    app.run_ok();
    let menus = app.state().workspace.as_ref().unwrap().menu_state(&app.ctx);
    use Command::*;
    // It has no foreign keys at all.
    assert!(!menus.is_lit(AddForeignKey));
    for command in [
        NewTable,
        RenameTable,
        TruncateTable,
        DeleteTable,
        Import,
        Export,
        Filters,
        NewQuery,
        Refresh,
        Copy,
        Flip,
        AddRow,
        DeleteRows,
        SetNull,
    ] {
        assert!(menus.is_lit(command), "{command:?}");
    }
}

/// A table with nothing in it says so, and offers the ways there are to fill it.
#[test]
fn an_empty_table_offers_a_row_and_an_import() {
    let Some((site, mut app)) = web_stats() else { return };
    double_click(&mut app, Role::ListBoxOption, "daily_totals");
    wait_until(&mut app, "what's in it", |a| said(a, "This table is empty."));
    assert!(app.query_by_label("Insert Row").is_some());
    let fx = Fixture::new();
    let path = file(&fx, "days.csv", b"day,views\n2026-12-01,10\n2026-12-01,5\n2026-12-02,7\n");
    app.state_mut().workspace.as_mut().unwrap().import_next_from(path);
    app.get_by_role_and_label(Role::Button, "Import…").click();
    app.run_ok();
    wait_for(&mut app, "3 rows · 2 columns");
    next(&mut app);
    checked(&mut app);
    next(&mut app);
    wait_for(&mut app, "Import 3 rows into daily_totals?");
    app.get_by_role_and_label(Role::Button, "Import 3 rows").click();
    wait_for(&mut app, "Imported 3 rows into daily_totals");
    // Two of them are one day's, which the table adds up by itself.
    wait_until(&mut app, "its rows", |a| said(a, "2026-12-02") && !said(a, "This table is empty."));
    assert_eq!(site.column("SELECT toString(sum(views)) FROM daily_totals"), ["22"]);
}

/// Someone of the server's who may only read, as many who look at one are.
struct Reader<'a>(&'a Site, String);

impl Drop for Reader<'_> {
    fn drop(&mut self) {
        self.0.run(&format!("DROP USER IF EXISTS {}", self.1));
    }
}

/// The toolbar says so and why, the rows are there all the same, and a SQL tab isn't offered as
/// the way to change them, as the server would refuse it.
#[test]
fn a_login_that_only_reads_is_marked() {
    let Some(site) = Site::new(WEB_STATS) else { return };
    let (name, password) = (format!("reader_of_{}", site.name()), "look-only");
    let reader = Reader(&site, name.clone());
    site.run(&format!(
        "CREATE USER {name} IDENTIFIED BY '{password}' SETTINGS readonly = 1;\nGRANT SELECT ON {}.* TO {name}",
        site.name()
    ));
    let mut config = site.config.clone();
    config.server.user = name;
    let size = egui::vec2(1280.0, 800.0);
    let mut app = workspace_with(config, Some(password.into()), Theme::Light, 1.0, size);
    wait_until(&mut app, "the tables list", |a| listed(a, "users"));
    let mark = painted(&app).into_iter().find(|(text, ..)| text == "Read-only").expect("the mark").2;
    let why = db::LOGIN_READS;
    app.event(Event::PointerMoved(mark.center()));
    wait_until(&mut app, "why", |a| said(a, why));
    open(&mut app, "users");
    assert!(said(&app, "User 3"));
    press(&mut app, Command::AddRow);
    assert!(said(&app, why));
    assert_eq!(staged(&app), 0);
    run(&mut app, "INSERT INTO users (id, name) VALUES (1, 'no')");
    wait_until(&mut app, "the server's own words", |a| said(a, "Not enough privileges"));
    drop(app);
    drop(reader);
}

// ---- Query tabs -------------------------------------------------------------------

/// Types `sql` in a new query tab and runs it.
fn run(app: &mut WorkspaceApp, sql: &str) {
    app.key_press_modifiers(Modifiers::COMMAND, Key::T);
    app.run_ok();
    app.get_by_label("SQL editor").focus();
    app.run_ok();
    app.event(Event::Text(sql.into()));
    app.key_press(Key::Escape);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
}

/// A tab's row limit goes where ClickHouse takes one: before what the query's set to and the
/// format it's asked for in. Joined by UNION it would limit only the last SELECT, so there the
/// tab keeps no more than that itself.
#[test]
fn a_row_limit_goes_where_clickhouse_takes_it() {
    let Some((_site, mut app)) = web_stats() else { return };
    let many = "SELECT number AS n FROM numbers(3000)";
    run(&mut app, &format!("{many} SETTINGS max_threads = 1"));
    wait_until(&mut app, "the first 1,000", |a| said(a, "LIMIT 1,000 added"));
    run(&mut app, &format!("{many} FORMAT JSONEachRow"));
    wait_until(&mut app, "the first 1,000, as JSON", |a| {
        said(a, "{\"n\":0}") && said(a, "LIMIT 1,000 added")
    });
    run(&mut app, &format!("{many} LIMIT 1 BY n"));
    wait_until(&mut app, "one of each, the first 1,000", |a| said(a, "LIMIT 1,000 added"));
    run(&mut app, &format!("{many} UNION ALL {many}"));
    wait_until(&mut app, "the first of both", |a| said(a, "first 1,000 of 6,000 rows"));
    // A mistake after the LIMIT is said to be where it was written.
    run(&mut app, "SELECT 1\nSETTINGS max_threads = = 1");
    wait_until(&mut app, "where it's wrong", |a| said(a, "(line 2, column 24)"));
}

/// What the message about rows points at: a SQL tab changes them, and the table shows it.
#[test]
fn a_sql_tab_changes_what_the_grid_can_t() {
    let Some((site, mut app)) = web_stats() else { return };
    run(&mut app, "ALTER TABLE users UPDATE name = 'Grace' WHERE id = 1042 SETTINGS mutations_sync = 1");
    // A server that's busy with others' changes gets to it late.
    common::wait_until_within(&mut app, "it's done", Duration::from_secs(60), |a| said(a, "Done"));
    open(&mut app, "users");
    assert!(said(&app, "Grace"));
    // What it can't do says why, in the server's words.
    run(&mut app, "SELECT nmae FROM users");
    wait_until(&mut app, "why not", |a| said(a, "nmae"));
    // A table made in a tab is in the list when it's done.
    run(&mut app, "CREATE TABLE made_here (id UInt8) ENGINE = Memory");
    wait_until(&mut app, "the new table", |a| listed(a, "made_here"));
    assert!(site.name().starts_with("web_"));
}

/// A result's columns have their types as the table's own do: ClickHouse tells them apart by
/// their capitals, and has names of anyone's in some.
#[test]
fn a_result_s_types_are_as_clickhouse_writes_them() {
    let Some((_site, mut app)) = web_stats() else { return };
    run(&mut app, "SELECT user_id, action, CAST('Big' AS Enum8('Big' = 1)) AS s FROM events LIMIT 1");
    wait_until(&mut app, "the row", |a| said(a, "1 row ·"));
    for written in ["UInt64", "LowCardinality(String)", "Enum8('Big' = 1)"] {
        assert!(said(&app, written), "{written}");
    }
}

/// Stop ends it on the server too, and the tab goes on with what it had set.
#[test]
fn stop_ends_a_query() {
    let Some((_site, mut app)) = web_stats() else { return };
    run(&mut app, "SET max_threads = 3");
    wait_until(&mut app, "it's done", |a| said(a, "Done"));
    let sql = "SELECT count() FROM system.numbers WHERE NOT ignore(sipHash128(number, 'web_stop'))";
    again(&mut app, sql);
    wait_until(&mut app, "Stop", |a| has(a, Role::Button, "Stop"));
    app.get_by_role_and_label(Role::Button, "Stop").click();
    wait_until(&mut app, "it's stopped", |a| said(a, "Stopped"));
    let left = "SELECT 'left: ' || toString(countIf(query LIKE '%web_st' || 'op%')) || ', threads: ' \
        || toString(getSetting('max_threads')) FROM system.processes";
    again(&mut app, left);
    wait_until(&mut app, "that it's gone", |a| said(a, "left: 0, threads: 3"));
}

/// Runs other SQL in the same tab.
fn again(app: &mut WorkspaceApp, sql: &str) {
    app.get_by_label("SQL editor").focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.event(Event::Text(sql.into()));
    app.key_press(Key::Escape);
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
}

/// Otto is told what each is and how it's kept, and no value from any row.
#[test]
fn otto_is_told_how_the_rows_are_kept() {
    use common::fake_ai::*;
    let Some((_site, mut app)) = web_stats() else { return };
    let api = fake_api(vec![claude("Here:\n```sql\nSELECT uniq(user_id) FROM events;\n```")]);
    set_up(&mut app, &api);
    run(&mut app, "SELECT action, count() FROM events GROUP BY action");
    wait_until(&mut app, "its rows", |a| said(a, "search"));
    app.get_by_label("Message the AI").focus();
    app.run_ok();
    app.event(Event::Text("how many people came by".into()));
    app.run_ok();
    app.key_press(Key::Enter);
    wait_until(&mut app, "its answer", |a| said(a, "Here:"));
    let sent = body(&api, 0).to_string();
    for told in [
        "SQL for their ClickHouse database",
        "countries (dictionary)",
        "events_by_hour (materialized view)",
        "sorted by event_date, user_id",
        "partitioned by toYYYYMM(event_date)",
        "engine ReplacingMergeTree",
    ] {
        assert!(sent.contains(told), "{told}: {sent}");
    }
    for value in ["search", "Germany", "User 3"] {
        assert!(!sent.contains(value), "{value}: {sent}");
    }
}

/// The plan that goes with a query says how much of the table is read, though the query sets
/// something, and what a change would touch is counted without making it.
#[test]
fn otto_sees_what_is_read_and_counts_what_a_change_would_touch() {
    use common::fake_ai::*;
    let Some((_site, mut app)) = web_stats() else { return };
    let api = fake_api(vec![claude(
        "Mark them all:\n```sql\nALTER TABLE events UPDATE action = 'seen' WHERE action = 'view';\n```\n\
         ```sql count\nSELECT count() FROM events WHERE action = 'view';\n```",
    )]);
    set_up(&mut app, &api);
    run(&mut app, "SELECT count() AS n FROM events WHERE user_id = 1042 SETTINGS max_threads = 2");
    wait_until(&mut app, "its row", |a| said(a, "1 row"));
    app.get_by_label("SQL editor").focus();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.run_ok();
    app.get_by_role_and_label(Role::Button, "Optimize").click();
    app.run_ok();
    wait_until(&mut app, "the count", |a| said(a, "Changes 600 rows."));
    assert!(app.query_by_label_contains("Ran EXPLAIN · ").is_some());
    let sent = body(&api, 0);
    let question = sent["messages"][0]["content"].as_str().unwrap();
    assert!(question.contains("EXPLAIN for it") && question.contains("Granules: "), "{question}");
    let system = sent["system"][0]["text"].as_str().unwrap();
    assert!(system.contains("ClickHouse has no transactions"), "{system}");
    again(&mut app, "SELECT 'left: ' || toString(countIf(action = 'view')) AS n FROM events");
    wait_until(&mut app, "that none was changed", |a| said(a, "left: 600"));
}

/// Words in the Filters panel become a filter, its numbers written so that the server finds them:
/// 26.3 finds no 1.18 or 1.14 it's asked for in quotes.
#[test]
fn a_filter_otto_writes_finds_its_numbers() {
    use common::fake_ai::*;
    let Some((site, mut app)) = web_stats() else { return };
    site.run(
        "CREATE TABLE prices (id UInt32, net Float32, gross Float64) ORDER BY id;
         INSERT INTO prices SELECT number, number / 100, number / 100 - 0.04 FROM numbers(300)",
    );
    press(&mut app, Command::Refresh);
    wait_until(&mut app, "the new table", |a| listed(a, "prices"));
    open(&mut app, "prices");
    let api = fake_api(vec![claude(r#"{"where": "net = 1.18 OR net = '1.32'", "order_by": "gross DESC"}"#)]);
    set_up(&mut app, &api);
    press(&mut app, Command::Filters);
    app.get_by_role_and_label(Role::TextInput, "Describe the rows you want").focus();
    app.run_ok();
    app.event(Event::Text("the two on offer".into()));
    app.run_ok();
    app.key_press(Key::Enter);
    wait_until(&mut app, "the filter", |a| said(a, "Written in the bar above"));
    let bar = app.get_by_role_and_label(Role::TextInput, "WHERE").accesskit_node().value();
    assert_eq!(bar.as_deref(), Some("net = CAST(1.18 AS FLOAT) OR net = CAST(1.32 AS FLOAT)"));
    app.key_press(Key::Enter);
    wait_until(&mut app, "both", |a| said(a, "2 of 300 rows match"));
}

// ---- Exports ----------------------------------------------------------------------

/// Picks Export… from a table's menu, and a format.
fn export(app: &mut WorkspaceApp, table: &str, format: &str) {
    app.get_by_role_and_label(Role::ListBoxOption, table).click_secondary();
    app.run_ok();
    app.get_by_label("Export…").click();
    wait_until(app, "the dialog", |a| said(a, &format!("Export {table}")));
    app.get_by_role_and_label(Role::RadioButton, format).click();
    app.run_ok();
}

/// Saves what the dialog's to write, and gives it.
fn saved(app: &mut WorkspaceApp) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows");
    wait_until(app, "a preview", |a| {
        a.query_by_role_and_label(Role::Button, "Save…")
            .is_some_and(|save| !save.accesskit_node().is_disabled())
    });
    app.state_mut().workspace.as_mut().unwrap().save_next_export_to(path.clone());
    app.get_by_role_and_label(Role::Button, "Save…").click();
    wait_until(app, "it to be written", |a| said(a, "Exported ") && path.exists());
    std::fs::read_to_string(&path).unwrap()
}

/// Numbers are numbers and lists are lists, and a table's SQL makes it again. A dictionary takes
/// no rows, so its file has only those.
#[test]
fn exports_hold_what_the_table_does() {
    let Some((site, mut app)) = web_stats() else { return };
    site.run(
        "CREATE TABLE made (id UInt32, tags Array(String), size Map(String, UInt8), at Tuple(x Float64, y Float64))
             ORDER BY id;
         INSERT INTO made VALUES (1, ['a', 'it''s'], {'w': 3}, (1.5, 2))",
    );
    press(&mut app, Command::Refresh);
    wait_until(&mut app, "the new table", |a| listed(a, "made"));
    export(&mut app, "made", "JSON");
    let wanted = r#"{"id": 1, "tags": ["a", "it's"], "size": {"w": 3}, "at": {"x": 1.5, "y": 2}}"#;
    assert_eq!(saved(&mut app), format!("[\n  {wanted}\n]\n"));

    export(&mut app, "made", "SQL");
    app.get_by_label("Start with CREATE TABLE").click();
    wait_until(&mut app, "the table's own SQL", |a| said(a, "CREATE TABLE "));
    let sql = saved(&mut app);
    assert!(sql.starts_with("CREATE TABLE ") && sql.contains("VALUES\n  (1, "), "{sql}");
    site.run(&format!("DROP TABLE made SYNC;\n{sql}"));
    export(&mut app, "made", "JSON");
    assert_eq!(saved(&mut app), format!("[\n  {wanted}\n]\n"), "loaded back");

    export(&mut app, "countries", "SQL");
    assert!(app.query_by_label("Start with CREATE TABLE").is_none());
    let sql = saved(&mut app);
    assert!(sql.starts_with("INSERT INTO ") && sql.contains("('DE', 'Germany')"), "{sql}");
}

/// A query's rows are asked for again, with what it sets: without that there'd be other rows.
#[test]
fn a_query_that_sets_something_is_exported_with_it() {
    let Some((site, mut app)) = web_stats() else { return };
    site.run("SYSTEM STOP MERGES users;\nINSERT INTO users VALUES (1042, 'Newer', NULL)");
    run(&mut app, "SELECT name FROM users WHERE id = 1042 SETTINGS final = 1");
    wait_until(&mut app, "its row", |a| said(a, "Newer"));
    press(&mut app, Command::Export);
    wait_until(&mut app, "the dialog", |a| said(a, "Export "));
    assert_eq!(saved(&mut app), "name\nNewer\n");
}

// ---- The toolbar ------------------------------------------------------------------

// ---- Import -----------------------------------------------------------------------

/// The picked value of the dropdown labelled `label`.
fn picked(app: &WorkspaceApp, label: &str) -> String {
    app.get_by_role_and_label(Role::ComboBox, label).accesskit_node().value().unwrap_or_default().to_owned()
}

/// Each value ClickHouse would change as it takes it is told of before, though it says nothing
/// itself. What's left out of the file is said to be what it'll be, and nothing's looked up by a
/// key, as none is unique here.
#[test]
fn what_would_be_changed_is_told_before_an_import() {
    let Some((site, mut app)) = web_stats() else { return };
    let fx = Fixture::new();
    let csv = "event_date,user_id,action,price,seen_at\n\
               2026-12-01,1,view,1.5,2026-12-01 10:00:00\n\
               2026-02-31,2,view,1.5,2026-12-01 10:00:00\n\
               2026-12-01,-3,view,1.5,2026-12-01 10:00:00\n\
               2026-12-01,4,view,1.145,2026-12-01 10:00:00\n\
               2026-12-01,5,view,9.99,1969-12-01 10:00:00\n\
               2026-12-01,6,,2,2026-12-01T10:00:00+02:00\n";
    let path = file(&fx, "events.csv", csv.as_bytes());
    import_into(&mut app, "events", &path);
    wait_for(&mut app, "6 rows · 5 columns");
    next(&mut app);
    checked(&mut app);
    for told in [
        "1 row doesn't fit Date: row 3 2026-02-31",
        "1 row doesn't fit UInt64: row 4 -3",
        "1 row doesn't fit Decimal(9, 2): row 5 1.145",
        "1 row doesn't fit DateTime: row 6 1969-12-01 10:00:00",
        "Not in the file: country, left empty.",
    ] {
        assert!(shows(&app, told), "{told}: {:?}", painted(&app).iter().map(|(t, ..)| t).collect::<Vec<_>>());
    }
    assert!(!shows(&app, "is already there"), "no key to look by");
    assert!(app.query_by_role_and_label(Role::RadioButton, "Updates it").is_none());
    assert!(!button_enabled(&app, "Next"));
    let before = site.column("SELECT toString(count()) FROM events");
    let leave = app.query_all_by_label_contains("Leave out the").next().unwrap();
    leave.click();
    app.run_ok();
    next(&mut app);
    wait_for(&mut app, "into events?");
    // What runs is what's shown: one INSERT.
    assert!(shows(&app, "FROM input('c1 Nullable(String)"));
    assert!(!shows(&app, "in one transaction") && !said(&app, "WHAT RUNS, IN ONE TRANSACTION"));
    let go =
        app.query_all_by_label_contains("Import 1 row").find(|n| n.accesskit_node().role() == Role::Button);
    go.expect("one row's left: an empty action can't be NULL").click();
    app.run_ok();
    wait_for(&mut app, "Imported 1 row into events");
    let after = site.column("SELECT toString(count()) FROM events");
    assert_eq!(after[0].parse::<u64>().unwrap(), before[0].parse::<u64>().unwrap() + 1);
    assert_eq!(
        site.column("SELECT concat(toString(price), '|', country, '|', toString(seen_at)) FROM events WHERE user_id = 1"),
        ["1.5||2026-12-01 10:00:00"]
    );
}

/// A new table's rows are kept in the order of a column, its id if it has one, which can be
/// picked. There's no id made for it, as nothing here numbers rows.
#[test]
fn a_new_table_is_sorted_by_a_column_of_the_file() {
    let Some((site, mut app)) = web_stats() else { return };
    let fx = Fixture::new();
    let csv = "sku,price,added,active,wei,stock\n\
               A-1,9.50,2026-10-01,true,18446744073709551617,\n\
               B-2,12,2026-10-02,false,5,3\n";
    for (name, sorted) in [("by_first", None), ("by_added", Some("added")), ("by_none", Some("Nothing"))] {
        let path = file(&fx, &format!("{name}.csv"), csv.as_bytes());
        app.state_mut().workspace.as_mut().unwrap().import_next_from(path);
        press(&mut app, Command::Import);
        wait_for(&mut app, "2 rows · 6 columns");
        let new = app.query_by_label("A new table");
        if let Some(new) = new {
            new.click();
            app.run_ok();
        }
        next(&mut app);
        checked(&mut app);
        assert!(app.query_by_label_contains("id column").is_none());
        for (column, type_name) in
            [("sku", "String"), ("added", "Date32"), ("active", "Bool"), ("wei", "Int128")]
        {
            assert_eq!(picked(&app, &format!("{column} type")), type_name, "{column}");
        }
        assert_eq!(picked(&app, "Sorted by"), "sku");
        if let Some(column) = sorted {
            choose_in(&mut app, "Sorted by", column);
            assert_eq!(picked(&app, "Sorted by"), column);
        }
        next(&mut app);
        wait_for(&mut app, &format!("Import 2 rows into {name}?"));
        app.get_by_role_and_label(Role::Button, "Import 2 rows").click();
        let done = format!("Imported 2 rows into {name}");
        wait_until(&mut app, "the import", |a| shows(a, &done) || shows(a, "Import stopped"));
        let words: Vec<String> = painted(&app).into_iter().map(|(text, ..)| text).collect();
        assert!(shows(&app, &done), "{words:?}");
        wait_until(&mut app, "the new table in the list", |a| listed(a, name));
        let by = match sorted {
            None => "sku",
            Some("Nothing") => "",
            Some(column) => column,
        };
        let sql = format!(
            "SELECT sorting_key FROM system.tables WHERE database = '{}' AND name = '{name}'",
            site.name()
        );
        assert_eq!(site.column(&sql), [by]);
        assert_eq!(
            site.column(&format!(
                "SELECT toString((sku, price, added, active, wei, stock)) FROM {name} ORDER BY sku"
            )),
            ["('A-1',9.5,'2026-10-01',true,18446744073709551617,NULL)", "('B-2',12,'2026-10-02',false,5,3)"]
        );
    }
}

/// A row the server itself refuses is named by its place in the file, and nothing's kept.
#[test]
fn a_row_the_server_refuses_is_named() {
    let Some((site, mut app)) = web_stats() else { return };
    let fx = Fixture::new();
    let path = file(&fx, "people.csv", b"id,name\n1,Ada\n2,\"\"\n3,Eve\n");
    import_into(&mut app, "users", &path);
    wait_for(&mut app, "3 rows · 2 columns");
    next(&mut app);
    checked(&mut app);
    next(&mut app);
    wait_for(&mut app, "Import 3 rows into users?");
    app.get_by_role_and_label(Role::Button, "Import 3 rows").click();
    wait_for(&mut app, "Import stopped");
    assert!(shows(&app, "ow 3") && shows(&app, "named"), "{:?}", painted(&app));
    assert_eq!(site.column("SELECT toString(count()) FROM users WHERE id < 10"), ["0"]);
}

/// The table has the rows by the time a view on it fails, and it's said so, not that nothing
/// was imported.
#[test]
fn a_view_that_fails_is_said_to_and_the_rows_are_there() {
    let Some((site, mut app)) = web_stats() else { return };
    site.run(
        "CREATE TABLE long_names (name String) ORDER BY name;\n\
         CREATE MATERIALIZED VIEW names TO long_names AS \
         SELECT if(throwIf(name = 'Bo', 'too short') = 0, name, '') AS name FROM users",
    );
    open(&mut app, "users");
    let fx = Fixture::new();
    let path = file(&fx, "people.csv", b"id,name\n1,Ada\n2,Bo\n");
    import_into(&mut app, "users", &path);
    wait_for(&mut app, "2 rows · 2 columns");
    next(&mut app);
    checked(&mut app);
    next(&mut app);
    wait_for(&mut app, "Import 2 rows into users?");
    app.get_by_role_and_label(Role::Button, "Import 2 rows").click();
    wait_for(&mut app, "Imported, but a view failed");
    assert!(shows(&app, "All 2 rows are in users, but a view") && shows(&app, "too short"));
    assert!(shows(&app, "names"), "which one");
    assert_eq!(site.column("SELECT toString(count()) FROM users WHERE id < 10"), ["2"]);
}

/// Its databases are the server's, without its own, and picking one asks for a window on it. Those
/// aren't schemas, so there's no list of them beside it.
#[test]
fn the_toolbar_goes_to_another_database() {
    let Some((site, mut app)) = web_stats() else { return };
    assert_eq!(app.query_all_by_role(Role::ComboBox).filter(|c| c.rect().top() < 50.0).count(), 1);
    app.get_by_role_and_label(Role::ComboBox, site.name()).click();
    let there = |a: &WorkspaceApp, name: &str| has(a, Role::MenuItemRadio, name);
    wait_until(&mut app, "the list", |a| there(a, "default") && there(a, site.name()));
    for own in ["system", "INFORMATION_SCHEMA", "information_schema"] {
        assert!(!there(&app, own), "{own}");
    }
    app.get_by_role_and_label(Role::MenuItemRadio, "default").click();
    app.run_ok();
    let picked = ottosql::workspace::Action::OpenDatabase("default".into());
    assert!(app.state().actions.contains(&picked), "{:?}", app.state().actions);
}

// ---- A server that goes away ------------------------------------------------------

/// Out of reach, the toolbar says so and tries again, in place of its buttons, a sort's let go
/// with its rows as they were, and a query says why; back, all of it goes on.
#[test]
fn a_server_out_of_reach_is_said_and_gone_back_to() {
    let Some(mut site) = Site::new(WEB_STATS) else { return };
    let straight = site.config.server.clone();
    let proxy = Proxy::to(&straight.host, straight.port);
    (site.config.server.host, site.config.server.port) = ("127.0.0.1".into(), proxy.port);
    let mut app = site.window(Theme::Light, 1.0);
    site.config.server = straight;
    open(&mut app, "users");
    let sort = |app: &mut WorkspaceApp| {
        let header = painted(app).into_iter().find(|(text, ..)| text.starts_with("name")).unwrap().2.center();
        app.event(Event::PointerMoved(header));
        click_at(app, header);
    };
    // By name, 10 comes after 1.
    let third = |app: &WorkspaceApp| {
        let mut names: Vec<_> =
            painted(app).into_iter().filter(|(text, ..)| text.starts_with("User ")).collect();
        names.sort_by(|a, b| a.2.top().total_cmp(&b.2.top()));
        names[2].0.clone()
    };
    assert_eq!(third(&app), "User 2");
    proxy.cut();
    proxy.refuse(true);
    let started = std::time::Instant::now();
    sort(&mut app);
    wait_until(&mut app, "that it's lost", |a| said(a, "Lost the connection"));
    wait_until(&mut app, "the sort given up", |a| said(a, "Couldn't reach the server"));
    assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!(third(&app), "User 2", "the rows stay as they were");
    assert!(app.query_by_label("Retry now").is_some() && app.query_by_label("New query").is_none());
    run(&mut app, "SELECT 'it is ' || 'back'");
    wait_until(&mut app, "why not", |a| said(a, "Couldn't reach the server"));
    proxy.refuse(false);
    if let Some(retry) = app.query_by_label("Retry now") {
        retry.click();
    }
    wait_until(&mut app, "the toolbar's buttons", |a| a.query_by_label("New query").is_some());
    app.key_press_modifiers(Modifiers::COMMAND, Key::Enter);
    wait_until(&mut app, "the query", |a| said(a, "it is back"));
    app.get_by_role_and_label(Role::Tab, "users").click();
    app.run_ok();
    sort(&mut app);
    wait_until(&mut app, "the sort", |a| third(a) == "User 10");
}

// ---- Pictures ---------------------------------------------------------------------

#[test]
fn render_the_import() {
    let Some(out) = render_dir() else { return };
    let Some(site) = Site::new(WEB_STATS) else { return };
    let fx = Fixture::new();
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let mut app = site.window(theme, 2.0);
        let save = |app: &mut WorkspaceApp, step: &str| {
            app.render().unwrap().save(out.join(format!("ch-import-{step}-{name}.png"))).unwrap()
        };
        let csv = "event_date,user_id,action,price,seen_at\n\
                   2026-12-01,1042,view,1.5,2026-12-01 10:00:00\n\
                   2026-02-31,1043,cart,24.90,2026-12-01 10:02:00\n\
                   2026-12-01,-3,view,0,2026-12-01 10:03:00\n\
                   2026-12-02,1044,buy,24.905,2026-12-02 08:00:00\n";
        let path = file(&fx, "events.csv", csv.as_bytes());
        import_into(&mut app, "events", &path);
        wait_for(&mut app, "4 rows · 5 columns");
        next(&mut app);
        checked(&mut app);
        save(&mut app, "columns");
        app.get_by_label("Leave out the 3 rows with problems").click();
        app.run_ok();
        next(&mut app);
        wait_for(&mut app, "into events?");
        save(&mut app, "review");
        app.get_by_role_and_label(Role::Button, "Back").click();
        app.run_ok();
        app.get_by_label("A new table").click();
        app.run_ok();
        checked(&mut app);
        save(&mut app, "new");
        app.get_by_role_and_label(Role::ComboBox, "Sorted by").click();
        app.run_ok();
        save(&mut app, "sorted");
    }
}

#[test]
fn render_the_window() {
    let Some(dir) = render_dir() else { return };
    let Some(site) = Site::new(WEB_STATS) else { return };
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let mut app = site.window(theme, 2.0);
        open(&mut app, "events");
        app.render().unwrap().save(dir.join(format!("clickhouse-rows-{name}.png"))).unwrap();
        to_structure(&mut app);
        app.render().unwrap().save(dir.join(format!("clickhouse-structure-{name}.png"))).unwrap();
        flip(&mut app);
        app.get_by_role(Role::Grid).focus();
        app.run_ok();
        app.key_press(Key::ArrowDown);
        app.run_ok();
        press(&mut app, Command::AddRow);
        app.render().unwrap().save(dir.join(format!("clickhouse-not-yet-{name}.png"))).unwrap();
        run(
            &mut app,
            "SELECT action, count() AS times, uniq(user_id) AS people\nFROM events GROUP BY action ORDER BY times DESC",
        );
        wait_until(&mut app, "its rows", |a| said(a, "search"));
        app.render().unwrap().save(dir.join(format!("clickhouse-query-{name}.png"))).unwrap();
        for table in ["countries", "events_by_hour", "users", "sessions"] {
            double_click(&mut app, Role::ListBoxOption, table);
            wait_for_structure(&mut app);
            app.run_ok();
            app.render().unwrap().save(dir.join(format!("clickhouse-{table}-{name}.png"))).unwrap();
        }
    }
}
