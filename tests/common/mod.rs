//! Shared set-up for the UI tests: an app over a temporary library and
//! in-memory secrets, plus helpers to drive it and wait on real I/O.

#![allow(dead_code)]

pub mod fake_ai;
pub mod importing;
pub mod updates;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

use egui::os::OperatingSystem;
use egui::{Role, Theme, ThemePreference, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use ottosql::ConnectApp;
use ottosql::last_session::{LastSession, Saved};
use ottosql::library::Library;
use ottosql::model::{ConnectionConfig, Draft, Driver, Environment};
use ottosql::secrets::{MemorySecrets, SecretStore};
use ottosql::settings::Settings;
use sqlx::Connection as _;

pub type App = Harness<'static, ConnectApp>;

pub struct Fixture {
    pub dir: tempfile::TempDir,
    pub secrets: Arc<MemorySecrets>,
}

impl Fixture {
    pub fn new() -> Self {
        Self { dir: tempfile::tempdir().unwrap(), secrets: Arc::default() }
    }

    pub fn library_path(&self) -> PathBuf {
        self.dir.path().join("connections.json")
    }

    pub fn settings_path(&self) -> PathBuf {
        Settings::beside(&self.library_path())
    }

    pub fn session_path(&self) -> PathBuf {
        LastSession::beside(&self.library_path())
    }

    /// The windows saved for the next launch to reopen.
    pub fn saved_windows(&self) -> Saved {
        LastSession::load(self.session_path()).1
    }

    pub fn seed(&self, configs: &[ConnectionConfig]) {
        let (mut library, _) = Library::load(self.library_path());
        for c in configs {
            library.upsert(c.clone());
        }
        library.save().unwrap();
    }

    pub fn harness(&self, theme: Theme) -> App {
        self.harness_on(theme, OperatingSystem::Nix)
    }

    pub fn harness_on(&self, theme: Theme, os: OperatingSystem) -> App {
        self.harness_with(theme, os, 1.0)
    }

    /// Drawn at `scale` pixels per point (2 for a Retina screen).
    pub fn harness_scaled(&self, theme: Theme, scale: f32) -> App {
        self.harness_with(theme, OperatingSystem::Nix, scale)
    }

    pub fn harness_with(&self, theme: Theme, os: OperatingSystem, scale: f32) -> App {
        self.launch(theme, os, scale, false, Box::new(|app| app))
    }

    /// The app as `harness_with` makes it, then given to `then` as `main` would
    /// before it opens: told the first launch's sample failed, say.
    pub fn harness_then(
        &self,
        theme: Theme,
        os: OperatingSystem,
        scale: f32,
        then: impl FnOnce(ConnectApp) -> ConnectApp + 'static,
    ) -> App {
        self.launch(theme, os, scale, false, Box::new(then))
    }

    /// The app as it launches for real: reopening the windows saved beside the
    /// library, and saving those open there (WIN-8).
    pub fn reopening(&self) -> App {
        self.launch(Theme::Light, OperatingSystem::Nix, 1.0, true, Box::new(|app| app))
    }

    /// The app with its passwords and AI keys in files beside the library,
    /// locked by `vault`: never the real Keychain.
    pub fn harness_with_files(&self, theme: Theme, scale: f32, vault: Arc<ottosql::vault::Vault>) -> App {
        use ottosql::ai::{self, ApiKeys};
        use ottosql::secrets::FileSecrets;
        let (library, warning) = Library::load(self.library_path());
        let (settings, _) = Settings::load(self.settings_path());
        let passwords = FileSecrets::beside(&self.library_path());
        let (secrets, _) = FileSecrets::open(passwords.clone(), vault.clone());
        let secrets: Arc<dyn SecretStore> = Arc::new(secrets);
        let mut harness = Harness::builder()
            .with_size(vec2(1100.0, 760.0))
            .with_pixels_per_point(scale)
            .with_theme(theme)
            .with_os(OperatingSystem::Nix)
            .build_eframe(move |cc| {
                ottosql::theme::install(&cc.egui_ctx);
                let (keys, _) = ApiKeys::open(ApiKeys::beside(&passwords), vault);
                ai::install(&cc.egui_ctx, ai::Service { keys, api: ai::Api::default() });
                ConnectApp::new(library, warning, secrets).with_settings(settings)
            });
        harness.ctx.set_theme(ThemePreference::from(theme));
        harness.run_ok();
        harness
    }

    fn launch(
        &self,
        theme: Theme,
        os: OperatingSystem,
        scale: f32,
        reopening: bool,
        then: Box<dyn FnOnce(ConnectApp) -> ConnectApp>,
    ) -> App {
        let (library, warning) = Library::load(self.library_path());
        let (settings, _) = Settings::load(self.settings_path());
        let last_session = reopening.then(|| {
            let (last_session, saved, _) = LastSession::load(self.session_path());
            let reopen = if settings.startup.reopen { saved.known(&library) } else { Saved::default() };
            (last_session, reopen)
        });
        let secrets: Arc<dyn SecretStore> = self.secrets.clone();
        let mut harness = Harness::builder()
            .with_size(vec2(1100.0, 760.0))
            .with_pixels_per_point(scale)
            .with_theme(theme)
            .with_os(os)
            .build_eframe(move |cc| {
                ottosql::theme::install(&cc.egui_ctx);
                let app = ConnectApp::new(library, warning, secrets).with_settings(settings);
                then(match last_session {
                    Some((last_session, reopen)) => app.with_last_session(last_session, reopen),
                    None => app,
                })
            });
        harness.ctx.set_theme(ThemePreference::from(theme));
        harness.run_ok();
        harness
    }
}

pub fn server(name: &str, driver: Driver, env: Environment, host: &str, db: &str) -> ConnectionConfig {
    let mut d = Draft::new();
    d.name = name.into();
    d.set_driver(driver);
    d.environment = Some(env);
    d.host = host.into();
    d.user = "app".into();
    d.database = db.into();
    d.to_config(false).unwrap()
}

pub fn sqlite_connection(name: &str, path: &Path) -> ConnectionConfig {
    file_connection(Driver::Sqlite, name, path)
}

pub fn file_connection(driver: Driver, name: &str, path: &Path) -> ConnectionConfig {
    let mut d = Draft::new();
    d.name = name.into();
    d.set_driver(driver);
    d.path = path.display().to_string();
    d.to_config(false).unwrap()
}

/// A SQLite file with three empty tables.
pub fn sqlite_file(path: &Path) {
    block_on(async {
        let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(path).create_if_missing(true);
        let mut conn = sqlx::sqlite::SqliteConnection::connect_with(&opts).await.unwrap();
        for table in ["customers", "orders", "invoices"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY)")))
                .execute(&mut conn)
                .await
                .unwrap();
        }
        conn.close().await.unwrap();
    });
}

/// The sample database with `customers` rows.
pub fn sample_file(path: &Path, customers: u64) {
    block_on(async { ottosql::sample::create_sqlite(path, customers).await.unwrap() });
}

/// A shop with more to its structure than the sample: keys both ways, checks,
/// indexes, a trigger, comments and a view, as in the structure view's mockup.
pub const SHOP: &str = "
CREATE TABLE plans (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    monthly_price NUMERIC NOT NULL CHECK (monthly_price > 0),
    seats INTEGER -- NULL means unlimited
);
CREATE TABLE customers (
    id INTEGER PRIMARY KEY,
    email TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    plan TEXT NOT NULL REFERENCES plans(name) ON UPDATE CASCADE,
    country TEXT,
    signed_up DATE NOT NULL DEFAULT (date('now')),
    mrr NUMERIC NOT NULL DEFAULT 0 CHECK (mrr >= 0),
    tags JSON,
    notes TEXT -- internal; never shown to the customer
);
CREATE INDEX customers_plan_idx ON customers (plan);
CREATE INDEX customers_signed_up_idx ON customers (signed_up DESC);
CREATE TRIGGER customers_name_trim AFTER INSERT ON customers
BEGIN
    UPDATE customers SET name = trim(NEW.name) WHERE id = NEW.id;
END;
CREATE TABLE documents (id INTEGER PRIMARY KEY, title TEXT NOT NULL, body TEXT NOT NULL);
CREATE VIEW scale_customers AS SELECT id, email, mrr FROM customers WHERE plan = 'scale';
INSERT INTO plans (name, monthly_price, seats) VALUES ('starter', 49, 3), ('growth', 149, 10), ('scale', 499, NULL);
INSERT INTO customers (email, name, plan, country, mrr)
    VALUES ('grace@mail.dev', 'Grace Hopper', 'scale', 'US', 499), ('alan@corp.io', '  Alan Turing ', 'growth', 'GB', 149);
";

/// The shop's tables, keys and checks, with `customers` of the sample's rows in place of its two:
/// what the README's screenshots show.
pub fn full_shop_file(path: &Path, customers: u64) {
    let rows = path.with_file_name("sample-rows.sqlite3");
    sample_file(&rows, customers);
    shop_file(path);
    sqlite_run(
        path,
        &format!(
            "ATTACH DATABASE '{}' AS s; DELETE FROM customers; \
             INSERT INTO customers SELECT * FROM s.customers; DETACH DATABASE s;",
            rows.display()
        ),
    );
}

/// A workspace on `db` for the README's screenshots: a connection called `name`, in `theme`, at
/// 2x, 1280 points wide and `height` tall (800 but where more has to fit).
pub fn readme_workspace(db: &Path, name: &str, theme: Theme, height: f32) -> WorkspaceApp {
    workspace_with(sqlite_connection(name, db), None, theme, 2.0, vec2(1280.0, height))
}

/// The file a README screenshot is saved as: `readme-<name>.png` in light, `readme-<name>-dark.png`
/// in dark, for the README's `<picture>`s to choose between.
pub fn readme_png(name: &str, theme: Theme) -> String {
    match theme {
        Theme::Light => format!("readme-{name}.png"),
        Theme::Dark => format!("readme-{name}-dark.png"),
    }
}

/// Readies a render for the README: a Mac's key labels, and the pointer gone, so nothing is
/// hovered and no pointer is drawn.
pub fn for_the_readme<S>(app: &mut Harness<'_, S>) {
    app.ctx.set_os(OperatingSystem::Mac);
    app.event(egui::Event::PointerGone);
    for _ in 0..3 {
        app.step();
    }
    app.run_ok();
}

/// The first column of each row `sql` returns, from the SQLite file at `path`, as text.
pub fn sqlite_column(path: &Path, sql: &str) -> Vec<Option<String>> {
    block_on(async {
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(path);
        let mut conn = sqlx::SqliteConnection::connect_with(&options).await.unwrap();
        let rows: Vec<(Option<String>,)> =
            sqlx::query_as(sqlx::AssertSqlSafe(sql.to_owned())).fetch_all(&mut conn).await.unwrap();
        conn.close().await.unwrap();
        rows.into_iter().map(|(v,)| v).collect()
    })
}

/// Runs `sql` on the SQLite file at `path`, to set up a test.
pub fn sqlite_run(path: &Path, sql: &str) {
    block_on(async {
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(path);
        let mut conn = sqlx::SqliteConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_owned())).execute(&mut conn).await.unwrap();
        conn.close().await.unwrap();
    })
}

pub fn shop_file(path: &Path) {
    sql_on_file(path, SHOP);
}

/// Runs SQL on a SQLite file, making it if it isn't there.
pub fn sql_on_file(path: &Path, sql: &'static str) {
    block_on(async {
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(path).create_if_missing(true);
        let mut conn = sqlx::SqliteConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sql).execute(&mut conn).await.unwrap();
        conn.close().await.unwrap();
    });
}

pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(future)
}

/// The live server the environment variable `var` names, as
/// `user:password@host:port[/database]`: a saved-connection shape and its password.
pub fn config_from_env(var: &str, driver: Driver) -> Option<(ConnectionConfig, String)> {
    Some(config_from_spec(&std::env::var(var).ok()?, driver))
}

/// A live server named as `user:password@host:port[/database]`: a
/// saved-connection shape and its password.
pub fn config_from_spec(spec: &str, driver: Driver) -> (ConnectionConfig, String) {
    let (credentials, address) = spec.rsplit_once('@').expect("expected user:password@host:port");
    let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
    let (host_port, database) = address.split_once('/').unwrap_or((address, ""));
    let (host, port) = host_port.rsplit_once(':').expect("expected host:port");

    let mut draft = Draft::new();
    draft.set_driver(driver);
    draft.host = host.into();
    draft.port = port.into();
    draft.user = user.into();
    draft.database = database.into();
    (draft.to_config(false).unwrap(), password.to_owned())
}

/// Steps the UI until a label containing `text` appears; I/O runs on real threads.
pub fn wait_for<S>(harness: &mut Harness<'_, S>, text: &str) {
    wait_until(harness, &format!("“{text}”"), |h| h.query_all_by_label_contains(text).next().is_some());
}

/// Steps the UI until `ready` holds, failing after 15 seconds.
pub fn wait_until<'a, S>(harness: &mut Harness<'a, S>, what: &str, ready: impl Fn(&Harness<'a, S>) -> bool) {
    wait_until_within(harness, what, Duration::from_secs(15), ready);
}

/// [`wait_until`], failing after `limit`.
pub fn wait_until_within<'a, S>(
    harness: &mut Harness<'a, S>,
    what: &str,
    limit: Duration,
    ready: impl Fn(&Harness<'a, S>) -> bool,
) {
    let deadline = Instant::now() + limit;
    loop {
        harness.step();
        if ready(harness) {
            harness.run_ok();
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn type_into<S>(harness: &mut Harness<'_, S>, label: &str, text: &str) {
    harness.get_by_label(label).focus();
    harness.run_ok();
    harness.get_by_label(label).type_text(text);
    harness.run_ok();
}

/// Scrolls the node into view, if it's in a list that has it out of view: a
/// click there lands on nothing, or on what's drawn over it. The tables list
/// of a shared test server grows with what other tests have made.
pub fn bring_into_view<S>(harness: &mut Harness<'_, S>, role: egui::accesskit::Role, label: &str) {
    let node = harness.get_by_role_and_label(role, label);
    let before = node.rect();
    node.scroll_to_me();
    // One to hand it the request, one to scroll, one to say where it is now: a
    // click aimed sooner is aimed at where it was.
    for _ in 0..3 {
        harness.step();
    }
    if harness.get_by_role_and_label(role, label).rect() != before {
        harness.run_ok();
    }
}

/// Two clicks in quick succession, on a row scrolled into view if need be. Each
/// queued event takes a step of its own, and steps are a quarter second apart,
/// too slow for a double-click; so the clock stands still while the clicks go in.
pub fn double_click<S>(harness: &mut Harness<'_, S>, role: egui::accesskit::Role, label: &str) {
    bring_into_view(harness, role, label);
    let node = harness.get_by_role_and_label(role, label);
    node.click();
    node.click();
    let now = harness.ctx.input(|i| i.time);
    harness.input_mut().time = Some(now);
    harness.step();
    harness.input_mut().time = None;
    harness.run_ok();
}

/// Presses at `from`, drags sideways by `dx` in steps, and lets go.
pub fn drag_sideways<S>(harness: &mut Harness<'_, S>, from: egui::Pos2, dx: f32) {
    let button = egui::PointerButton::Primary;
    let modifiers = egui::Modifiers::NONE;
    harness.event(egui::Event::PointerMoved(from));
    harness.run_ok();
    harness.event(egui::Event::PointerButton { pos: from, button, pressed: true, modifiers });
    harness.run_ok();
    for step in 1..=5 {
        harness.event(egui::Event::PointerMoved(from + egui::vec2(dx * step as f32 / 5.0, 0.0)));
        harness.run_ok();
    }
    let to = from + egui::vec2(dx, 0.0);
    harness.event(egui::Event::PointerButton { pos: to, button, pressed: false, modifiers });
    harness.run_ok();
}

pub fn set_text<S>(harness: &mut Harness<'_, S>, label: &str, text: &str) {
    harness.get_by_label(label).focus();
    harness.run_ok();
    harness.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    harness.run_ok();
    harness.get_by_label(label).type_text(text);
    harness.run_ok();
}

pub fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Each piece of text the last frame painted: what it says, how (its first
/// section's font and color) and where.
pub fn painted<S>(harness: &Harness<'_, S>) -> Vec<(String, egui::TextFormat, egui::Rect)> {
    fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::TextFormat, egui::Rect)>) {
        match shape {
            egui::Shape::Text(text) => {
                if let Some(section) = text.galley.job.sections.first() {
                    let rect = text.galley.rect.translate(text.pos.to_vec2());
                    out.push((text.galley.job.text.clone(), section.format.clone(), rect));
                }
            }
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for clipped in &harness.output().shapes {
        walk(&clipped.shape, &mut out);
    }
    out
}

/// What's drawn behind a point: the last solid rectangle over it.
pub fn ground<S>(harness: &Harness<'_, S>, at: egui::Pos2) -> egui::Color32 {
    fn walk(shape: &egui::Shape, at: egui::Pos2, out: &mut egui::Color32) {
        match shape {
            egui::Shape::Rect(r) if r.fill.is_opaque() && r.rect.contains(at) => *out = r.fill,
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, at, out)),
            _ => {}
        }
    }
    let mut out = egui::Color32::TRANSPARENT;
    for clipped in harness.output().shapes.iter().filter(|c| c.clip_rect.contains(at)) {
        walk(&clipped.shape, at, &mut out);
    }
    out
}

/// The share of a tab its definition or DDL panel takes, the panel's code
/// labelled `code`: the line under the panel's header against the line under
/// the strip above it, which runs the tab's width.
pub fn definition_share(app: &WorkspaceApp, code: &str) -> f32 {
    fn walk(shape: &egui::Shape, out: &mut Vec<(f32, f32, f32)>) {
        match shape {
            egui::Shape::LineSegment { points: [a, b], .. } if a.y == b.y && (b.x - a.x).abs() > 200.0 => {
                out.push((a.y, a.x.min(b.x), a.x.max(b.x)))
            }
            egui::Shape::Vec(shapes) => shapes.iter().for_each(|s| walk(s, out)),
            _ => {}
        }
    }
    let mut lines = Vec::new();
    app.output().shapes.iter().for_each(|clipped| walk(&clipped.shape, &mut lines));
    let (copy, definition) = (
        app.get_by_role_and_label(Role::Button, "Copy").rect(),
        app.get_by_role_and_label(Role::Code, code).rect(),
    );
    // The last line above each: the strip's above Copy, the header's above the definition.
    let above = |y: f32| *lines.iter().filter(|l| l.0 < y).max_by(|a, b| a.0.total_cmp(&b.0)).unwrap();
    let (strip, header) = (above(copy.top()), above(definition.top() + 1.0));
    (header.2 - header.1) / (strip.2 - strip.1)
}

/// Where to write PNG renders, when `OTTOSQL_RENDER_DIR` asks for them.
pub fn render_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(std::env::var_os("OTTOSQL_RENDER_DIR")?);
    std::fs::create_dir_all(&dir).unwrap();
    Some(dir)
}

/// A workspace on its own, filling the harness, as a data window shows it.
pub struct Standalone {
    pub workspace: Option<ottosql::workspace::Workspace>,
    /// What the workspace asked of its window, in order.
    pub actions: Vec<ottosql::workspace::Action>,
    config: ConnectionConfig,
    session: Option<ottosql::db::Session>,
    /// Last, so the workspace above drops while the runtime still runs.
    pub runtime: tokio::runtime::Runtime,
}

pub type WorkspaceApp = Harness<'static, Standalone>;

impl Standalone {
    pub fn stats(&self) -> ottosql::workspace::GridStats {
        self.workspace.as_ref().expect("workspace").stats()
    }
}

/// Waits for the structure of the table in front, read beside its rows. Adding rows, following
/// keys and a column's own rules need it, and on a slow machine the rows can be first.
pub fn wait_for_structure(app: &mut WorkspaceApp) {
    wait_until(app, "the table's structure", |a| a.state().workspace.as_ref().unwrap().structure_read());
}

/// A workspace connected to the SQLite file at `db`, tagged Local.
pub fn workspace_on(db: &Path, theme: Theme) -> WorkspaceApp {
    workspace_tagged(db, theme, Environment::Local)
}

/// A workspace connected to the SQLite file at `db`, tagged `environment`.
pub fn workspace_tagged(db: &Path, theme: Theme, environment: Environment) -> WorkspaceApp {
    workspace_scaled(db, theme, environment, 1.0)
}

/// The same, drawn at `scale` pixels per point (2 for a Retina screen).
pub fn workspace_scaled(db: &Path, theme: Theme, environment: Environment, scale: f32) -> WorkspaceApp {
    workspace_sized(db, theme, environment, scale, vec2(1100.0, 760.0))
}

/// The same, in a window of `size` points.
pub fn workspace_sized(
    db: &Path,
    theme: Theme,
    environment: Environment,
    scale: f32,
    size: egui::Vec2,
) -> WorkspaceApp {
    let mut config = sqlite_connection("sample", db);
    config.environment = environment;
    workspace_with(config, None, theme, scale, size)
}

/// A workspace on any connection: a live server's, given its password.
pub fn workspace_with(
    config: ConnectionConfig,
    password: Option<String>,
    theme: Theme,
    scale: f32,
    size: egui::Vec2,
) -> WorkspaceApp {
    window(config, password, theme, scale, size, |_| ()).0
}

/// Keeps a window from hearing anything of its server, until it's dropped.
pub struct HeldBack {
    _workers: [Sender<()>; WORKERS],
}

impl HeldBack {
    /// All that's asked of the server runs on these workers, and each is kept busy.
    fn on(runtime: &tokio::runtime::Runtime) -> Self {
        let (busy, all_busy) = channel();
        let _workers = std::array::from_fn(|_| {
            let (held, go) = channel::<()>();
            let busy = busy.clone();
            runtime.spawn(async move {
                busy.send(()).unwrap();
                let _ = go.recv();
            });
            held
        });
        for _ in 0..WORKERS {
            all_busy.recv_timeout(Duration::from_secs(10)).expect("each worker is kept busy");
        }
        Self { _workers }
    }
}

/// The same, and nothing it asks the server for comes until what's given with it is dropped: as
/// on a slow server, but every time.
pub fn workspace_held_back(
    config: ConnectionConfig,
    password: Option<String>,
    size: egui::Vec2,
) -> (WorkspaceApp, HeldBack) {
    window(config, password, Theme::Light, 1.0, size, HeldBack::on)
}

const WORKERS: usize = 2;

/// A window on a connection, and what `first` made of its runtime before it asked for anything.
fn window<T>(
    config: ConnectionConfig,
    password: Option<String>,
    theme: Theme,
    scale: f32,
    size: egui::Vec2,
    first: impl FnOnce(&tokio::runtime::Runtime) -> T,
) -> (WorkspaceApp, T) {
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(WORKERS).enable_all().build().unwrap();
    let (session, _) = runtime.block_on(ottosql::db::open(&config, password)).unwrap();
    let first = first(&runtime);
    let state = Standalone { runtime, config, session: Some(session), workspace: None, actions: Vec::new() };
    let mut harness = Harness::builder()
        .with_size(size)
        .with_pixels_per_point(scale)
        .with_theme(theme)
        .with_context_setup(ottosql::theme::install)
        .build_ui_state(
            |ui, s: &mut Standalone| {
                if s.workspace.is_none() {
                    let session = s.session.take().expect("session");
                    let handle = s.runtime.handle().clone();
                    s.workspace = Some(ottosql::workspace::Workspace::new(
                        &s.config,
                        session,
                        handle,
                        ui.ctx(),
                        egui::ViewportId::ROOT,
                    ));
                }
                let p = ottosql::theme::Palette::of(ui.ctx());
                if let Some(action) = s.workspace.as_mut().expect("workspace").ui(ui, &p) {
                    s.actions.push(action);
                }
                // Font colors, when switched on, as the app's windows do.
                ottosql::font_colors::recolor(ui.ctx());
            },
            state,
        );
    harness.ctx.set_theme(ThemePreference::from(theme));
    harness.run_ok();
    (harness, first)
}

/// The first column of the first row `sql` returns from the SQLite file, as text.
pub fn query_text(db: &Path, sql: &str) -> Option<String> {
    let sql = sql.to_owned();
    let path = db.to_owned();
    block_on(async move {
        let opts = sqlx::sqlite::SqliteConnectOptions::new().filename(path);
        let mut conn = sqlx::sqlite::SqliteConnection::connect_with(&opts).await.unwrap();
        let value: Option<String> =
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).fetch_one(&mut conn).await.unwrap();
        conn.close().await.unwrap();
        value
    })
}

/// An app whose library holds one SQLite connection to a sample database.
pub fn app_with_sample() -> (Fixture, App) {
    let fx = Fixture::new();
    let db = fx.dir.path().join("sample.sqlite3");
    sample_file(&db, 100);
    fx.seed(&[sqlite_connection("sample", &db)]);
    let app = fx.harness(Theme::Light);
    (fx, app)
}

pub fn connect(app: &mut App) {
    app.get_by_label("Connect").click();
    wait_until(app, "a data window", |a| {
        a.state().window_count() == 1 && a.query_by_role_and_label(Role::ListBoxOption, "customers").is_some()
    });
}

/// A TCP proxy in front of a server, for tests of a connection that drops.
/// [`Proxy::freeze`] stops passing anything on the connections already made,
/// without closing them, as a laptop asleep or a VPN switched leaves them;
/// connections made after go through. [`Proxy::cut`] closes them, as a server
/// restarting does, and [`Proxy::refuse`] turns new ones away, as one that's
/// down does. [`Proxy::lose`] drops one connection at one statement, before or
/// after the server has done it. Its threads end with the test.
pub struct Proxy {
    pub port: u16,
    /// How many connections it's taken, numbered from 0 as they came.
    taken: Arc<std::sync::atomic::AtomicU64>,
    /// Connections numbered below it pass nothing.
    frozen_below: Arc<std::sync::atomic::AtomicU64>,
    refusing: Arc<std::sync::atomic::AtomicBool>,
    /// Whether it's listening: not while it refuses.
    listening: Arc<std::sync::atomic::AtomicBool>,
    /// Both ends of every connection passed, to cut.
    open: Arc<std::sync::Mutex<Vec<std::net::TcpStream>>>,
    /// The statement whose connection is to go, and when.
    losing: Arc<std::sync::Mutex<Option<(String, Lose)>>>,
    /// How many more bytes go to the server before a connection's cut; no end to them at first.
    sendable: Arc<std::sync::atomic::AtomicU64>,
}

/// The same server through a proxy, unencrypted so that it can see the statements.
pub fn behind_a_proxy(
    mut config: ottosql::model::ConnectionConfig,
) -> (Proxy, ottosql::model::ConnectionConfig) {
    let proxy = Proxy::to(&config.server.host, config.server.port);
    config.server.host = "127.0.0.1".into();
    config.server.port = proxy.port;
    config.server.my_tls = ottosql::model::MyTls::Disabled;
    config.server.pg_ssl = ottosql::model::PgSsl::Disable;
    (proxy, config)
}

/// When [`Proxy::lose`] drops the connection. Whoever sent the statement sees
/// the same either way.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Lose {
    /// Before the server has it.
    Statement,
    /// Once the server has answered it, in place of the answer.
    Answer,
    /// Once the answer has been passed on, with new connections turned away too.
    Next,
}

impl Proxy {
    pub fn to(host: &str, port: u16) -> Self {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy = Self {
            port: listener.local_addr().unwrap().port(),
            taken: Arc::new(AtomicU64::new(0)),
            frozen_below: Arc::new(AtomicU64::new(0)),
            refusing: Arc::new(AtomicBool::new(false)),
            listening: Arc::new(AtomicBool::new(true)),
            open: Arc::default(),
            losing: Arc::default(),
            sendable: Arc::new(AtomicU64::new(u64::MAX)),
        };
        let (counting, frozen, refusing, listens, open, losing, sendable, host) = (
            proxy.taken.clone(),
            proxy.frozen_below.clone(),
            proxy.refusing.clone(),
            proxy.listening.clone(),
            proxy.open.clone(),
            proxy.losing.clone(),
            proxy.sendable.clone(),
            host.to_owned(),
        );
        let own = proxy.port;
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let mut listener = Some(listener);
            loop {
                // Refusing, it stops listening: connecting is refused, as to a
                // server that's down (which sqlx's pool keeps trying, unlike a
                // connection taken and closed). Then it listens again.
                if refusing.load(Ordering::SeqCst) {
                    listener = None;
                    listens.store(false, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                let Some(listening) = &listener else {
                    match TcpListener::bind(("127.0.0.1", own)) {
                        Ok(again) => {
                            again.set_nonblocking(true).unwrap();
                            listener = Some(again);
                            listens.store(true, Ordering::SeqCst);
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                    continue;
                };
                let client = match listening.accept() {
                    Ok((client, _)) => client,
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                };
                client.set_nonblocking(false).unwrap();
                let number = counting.fetch_add(1, Ordering::SeqCst);
                let Ok(server) = TcpStream::connect((host.as_str(), port)) else { continue };
                open.lock().unwrap().extend([client.try_clone().unwrap(), server.try_clone().unwrap()]);
                let ways = [(client.try_clone().unwrap(), server.try_clone().unwrap()), (server, client)];
                // Whether the next answer is the one to lose.
                let lost = Arc::new(std::sync::Mutex::new(None));
                for (way, (mut from, mut to)) in ways.into_iter().enumerate() {
                    let (frozen, losing, lost) = (frozen.clone(), losing.clone(), lost.clone());
                    let (refusing, sendable) = (refusing.clone(), sendable.clone());
                    std::thread::spawn(move || {
                        let mut buffer = [0u8; 16 * 1024];
                        while let Ok(n) = from.read(&mut buffer) {
                            if n == 0 {
                                break;
                            }
                            // Frozen: what came is held, and the line stays open.
                            while number < frozen.load(Ordering::SeqCst) {
                                std::thread::sleep(Duration::from_millis(50));
                            }
                            let gone = if way == 0 {
                                let mut losing = losing.lock().unwrap();
                                let held = |words: &str| {
                                    buffer[..n].windows(words.len()).any(|at| at == words.as_bytes())
                                };
                                let when = losing.take_if(|(words, _)| held(words)).map(|(_, when)| when);
                                *lost.lock().unwrap() = when;
                                let left = sendable.load(Ordering::SeqCst);
                                let too_many = left != u64::MAX && left < n as u64;
                                if left != u64::MAX {
                                    let left = if too_many { u64::MAX } else { left - n as u64 };
                                    sendable.store(left, Ordering::SeqCst);
                                }
                                when == Some(Lose::Statement) || too_many
                            } else {
                                let when = *lost.lock().unwrap();
                                if when == Some(Lose::Next) {
                                    refusing.store(true, Ordering::SeqCst);
                                    let _ = to.write_all(&buffer[..n]);
                                }
                                when.is_some()
                            };
                            if gone {
                                for end in [&from, &to] {
                                    let _ = end.shutdown(std::net::Shutdown::Both);
                                }
                                break;
                            }
                            if to.write_all(&buffer[..n]).is_err() {
                                break;
                            }
                        }
                        let _ = to.shutdown(std::net::Shutdown::Write);
                    });
                }
            }
        });
        proxy
    }

    /// Stops passing anything on every connection made so far.
    pub fn freeze(&self) {
        use std::sync::atomic::Ordering;
        self.frozen_below.store(self.taken.load(Ordering::SeqCst), Ordering::SeqCst);
    }

    /// Closes every connection made so far.
    pub fn cut(&self) {
        for stream in self.open.lock().unwrap().drain(..) {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Drops the connection the next statement with `words` in it goes over, and
    /// only that one, once. It can't see into an encrypted connection.
    pub fn lose(&self, words: &str, when: Lose) {
        *self.losing.lock().unwrap() = Some((words.to_owned(), when));
    }

    /// Drops the connection that goes past this many more bytes for the server, and only that one.
    pub fn cut_after(&self, bytes: u64) {
        self.sendable.store(bytes, std::sync::atomic::Ordering::SeqCst);
    }

    /// Whether [`Proxy::cut_after`] has yet to drop one.
    pub fn still_to_cut(&self) -> bool {
        self.sendable.load(std::sync::atomic::Ordering::SeqCst) != u64::MAX
    }

    /// Whether what [`Proxy::lose`] was told has yet to come by.
    pub fn still_to_lose(&self) -> bool {
        self.losing.lock().unwrap().is_some()
    }

    /// Turns new connections away, as a server that's down does: they're
    /// refused, as nothing listens. Or lets them through again, once it's
    /// listening, so a connection made next gets through.
    pub fn refuse(&self, refusing: bool) {
        use std::sync::atomic::Ordering;
        self.refusing.store(refusing, Ordering::SeqCst);
        let until = Instant::now() + Duration::from_secs(5);
        while self.listening.load(Ordering::SeqCst) == refusing && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Makes a DuckDB file with `sql` in it.
#[allow(dead_code)]
pub fn duckdb_file(path: &std::path::Path, sql: &str) {
    use duckdb::Connection;
    // What's linked beside DuckDB is there once the app has opened a file, any file.
    static PIECES: std::sync::Once = std::sync::Once::new();
    PIECES.call_once(|| {
        let dir = tempfile::tempdir().unwrap();
        let blank = dir.path().join("blank.duckdb");
        drop(Connection::open(&blank).unwrap());
        let config = file_connection(Driver::Duckdb, "blank", &blank);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(ottosql::db::test(&config, None)).unwrap();
    });
    Connection::open(path).unwrap().execute_batch(sql).unwrap();
}

/// A stand-in for a server that passes everything on to it, and counts the trips: each time the
/// app says something after the server has, it has waited for one.
pub struct Trips {
    pub port: u16,
    counted: std::sync::Arc<std::sync::Mutex<TripCount>>,
}

#[derive(Clone, Default)]
pub struct TripCount {
    pub connections: usize,
    pub trips: usize,
    /// Each connection's own.
    each: Vec<usize>,
    /// Each trip's connection, and how many bytes it asked with.
    asked: Vec<(usize, usize)>,
    /// The connections that wait for an answer.
    waiting: std::collections::HashSet<usize>,
    /// When something was last asked or answered.
    last: Option<Instant>,
}

impl TripCount {
    /// The most any one connection has made since `before`.
    pub fn longest(&self, before: &TripCount) -> usize {
        let was = before.each.iter().copied().chain(std::iter::repeat(0));
        self.each.iter().zip(was).map(|(now, was)| now - was).max().unwrap_or(0)
    }

    /// What has been asked since `before`, a trip a line.
    pub fn asked(&self, before: &TripCount) -> String {
        let new = &self.asked[before.asked.len()..];
        new.iter().map(|(connection, bytes)| format!("\n  connection {connection}: {bytes} bytes")).collect()
    }
}

impl Trips {
    pub fn to(host: &str, port: u16) -> Self {
        use std::net::{Shutdown, TcpListener, TcpStream};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let own = listener.local_addr().unwrap().port();
        let counted = std::sync::Arc::new(std::sync::Mutex::new(TripCount::default()));
        let (count, server) = (counted.clone(), (host.to_owned(), port));
        std::thread::spawn(move || {
            for app in listener.incoming() {
                let (Ok(app), Ok(server)) = (app, TcpStream::connect(&server)) else { continue };
                let _ = (app.set_nodelay(true), server.set_nodelay(true));
                let me = {
                    let mut count = count.lock().unwrap();
                    count.connections += 1;
                    count.each.push(0);
                    count.each.len() - 1
                };
                let pass = |from: &TcpStream, to: &TcpStream, up: bool| {
                    let (mut from, mut to) = (from.try_clone().unwrap(), to.try_clone().unwrap());
                    let count = count.clone();
                    std::thread::spawn(move || {
                        use std::io::{Read as _, Write as _};
                        let mut bytes = vec![0; 1 << 16];
                        while let Ok(n @ 1..) = from.read(&mut bytes) {
                            let mut count = count.lock().unwrap();
                            count.last = Some(Instant::now());
                            if !up {
                                count.waiting.remove(&me);
                            } else if count.waiting.insert(me) {
                                count.trips += 1;
                                count.each[me] += 1;
                                count.asked.push((me, n));
                            }
                            drop(count);
                            if to.write_all(&bytes[..n]).is_err() {
                                break;
                            }
                        }
                        let _ = to.shutdown(Shutdown::Both);
                        count.lock().unwrap().waiting.remove(&me);
                    });
                };
                pass(&app, &server, true);
                pass(&server, &app, false);
            }
        });
        Self { port: own, counted }
    }

    pub fn count(&self) -> TripCount {
        self.counted.lock().unwrap().clone()
    }

    /// Steps the UI until all that was asked has been answered, and nothing more has been for a
    /// while. An answer can take longer than that: MariaDB's about its views, while others are
    /// made and dropped.
    pub fn settle<S>(&self, app: &mut Harness<'_, S>) {
        wait_until(app, "a quiet server", |_| {
            let count = self.count();
            count.waiting.is_empty()
                && count.last.is_none_or(|last| last.elapsed() > Duration::from_millis(400))
        });
    }
}
