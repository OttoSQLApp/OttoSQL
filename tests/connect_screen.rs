//! Drives the real connect screen headlessly through its accessibility tree.
//!
//! Set `OTTOSQL_RENDER_DIR=/some/dir` to also write light and dark PNGs of the
//! screen there (rendered with wgpu).

mod common;

use common::*;
use egui::Theme;
use egui::os::OperatingSystem;
use egui_kittest::kittest::{NodeT, Queryable};
use ottosql::library::Library;
use ottosql::model::{Driver, Environment, MyTls, PgSsl};
use ottosql::secrets::SecretStore;

/// The first launch opens on the sample, a shop on a SQLite file beside the
/// library, and Enter opens its tables, nothing typed (design/sample-database.html, A).
#[test]
fn the_first_launch_opens_on_the_sample() {
    let fx = Fixture::new();
    let (mut library, _) = Library::load(fx.library_path());
    ottosql::sample::add_shop(&mut library).unwrap();
    let mut harness = fx.harness(Theme::Light);
    let path = fx.library_path().with_file_name("sample.sqlite3");
    assert_eq!(harness.get_by_label("Database file").value(), Some(path.display().to_string()));
    harness.key_press(egui::Key::Enter);
    wait_until(&mut harness, "the shop's tables", |a| {
        a.state().window_count() == 1
            && ["customers", "orders", "order_items", "products"]
                .iter()
                .all(|t| a.query_by_role_and_label(egui::accesskit::Role::ListBoxOption, t).is_some())
    });
}

/// A first launch whose sample couldn't be made opens on a new PostgreSQL
/// form, and says so over it under its own heading, not the library's
/// (design/sample-failed-heading.html, B).
#[test]
fn a_sample_that_can_t_be_made_says_so_over_the_form() {
    let fx = Fixture::new();
    let harness = fx.harness_then(Theme::Light, OperatingSystem::Nix, 1.0, |app| {
        app.with_sample_failure(unopenable_sample())
    });
    assert!(harness.query_by_label("The sample database couldn't be made").is_some());
    let line = "SQLite: unable to open database file. OttoSQL tries again at the next launch.";
    assert!(harness.query_by_label(line).is_some());
    assert!(harness.query_by_label("The connection library needs attention").is_none());
    assert_eq!(harness.get_by_label("Port").value().as_deref(), Some("5432"));
}

/// What the first launch says when SQLite can't open the sample's file.
fn unopenable_sample() -> ottosql::sample::ShopFailure {
    ottosql::sample::ShopFailure {
        heading: "The sample database couldn't be made",
        reason: "SQLite: unable to open database file".into(),
    }
}

#[test]
fn empty_library_opens_on_a_new_postgres_form() {
    let fx = Fixture::new();
    let harness = fx.harness(Theme::Light);
    assert!(harness.query_by_label("No saved connections yet").is_some());
    assert_eq!(harness.get_by_label("Host").value().as_deref(), Some("localhost"));
    assert_eq!(harness.get_by_label("Port").value().as_deref(), Some("5432"));
    assert!(harness.query_by_label("SSL mode").is_some());
}

/// Picks a database from the dropdown at the top of the form.
fn pick_driver(harness: &mut App, label: &str) {
    harness.get_by_label("Driver").click();
    harness.run_ok();
    harness.get_by_label(label).click();
    harness.run_ok();
}

#[test]
fn switching_driver_reshapes_the_form() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    assert_eq!(harness.get_by_label("Driver").value().as_deref(), Some("PostgreSQL"));

    pick_driver(&mut harness, "MySQL");
    assert_eq!(harness.get_by_label("Driver").value().as_deref(), Some("MySQL"));
    assert!(harness.query_by_label("SQLite").is_none(), "the list closes once one is picked");
    assert_eq!(harness.get_by_label("Port").value().as_deref(), Some("3306"));
    assert!(harness.query_by_label("TLS").is_some());

    // MariaDB has a choice of its own, with MySQL's settings.
    pick_driver(&mut harness, "MariaDB");
    assert_eq!(harness.get_by_label("Driver").value().as_deref(), Some("MariaDB"));
    assert_eq!(harness.get_by_label("Port").value().as_deref(), Some("3306"));
    assert!(harness.query_by_label("TLS").is_some());
    assert!(harness.query_by_label("Connect over SSH").is_some());

    pick_driver(&mut harness, "SQLite");
    assert!(harness.query_by_label("Host").is_none());
    assert!(harness.query_by_label("Database file").is_some());
    assert!(harness.query_by_label("Connect over SSH").is_none());
}

#[test]
fn test_connection_runs_the_real_sqlite_handshake() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("shop.sqlite3");
    sqlite_file(&db);
    let mut harness = fx.harness(Theme::Light);

    pick_driver(&mut harness, "SQLite");
    type_into(&mut harness, "Database file", &db.display().to_string());
    harness.get_by_label("Test connection").click();
    wait_for(&mut harness, "Opened shop.sqlite3 · SQLite 3.");
    assert!(harness.query_by_label_contains("3 tables").is_some());
}

#[test]
fn connect_saves_first_and_keeps_the_password_out_of_the_file() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    let port = closed_port();

    set_text(&mut harness, "Host", "127.0.0.1");
    set_text(&mut harness, "Port", &port.to_string());
    assert_eq!(harness.get_by_label("Host").value().as_deref(), Some("127.0.0.1"));
    type_into(&mut harness, "User", "postgres");
    type_into(&mut harness, "Password", "hunter2");

    harness.get_by_label("Connect").click();
    wait_for(&mut harness, &format!("Connection refused by 127.0.0.1:{port}"));

    let text = std::fs::read_to_string(fx.library_path()).unwrap();
    assert!(text.contains("127.0.0.1"));
    assert!(!text.contains("hunter2"));
    let (library, _) = Library::load(fx.library_path());
    let saved = &library.connections()[0];
    assert!(saved.password_saved);
    assert_eq!(fx.secrets.get(saved.id).unwrap().as_deref(), Some("hunter2"));
    // The new connection now sits in the library with a failed status.
    assert!(harness.query_by_label("127.0.0.1 · postgres").is_some());
}

#[test]
fn leaving_a_dirty_form_asks_first() {
    let fx = Fixture::new();
    fx.seed(&[
        server("app · postgres", Driver::Postgres, Environment::Local, "localhost", "app"),
        server("app · mysql", Driver::Mysql, Environment::Dev, "db.dev.internal", "appdb"),
    ]);
    let mut harness = fx.harness(Theme::Light);

    type_into(&mut harness, "Database", "_v2");
    harness.get_by_label("app · mysql").click();
    harness.run_ok();
    assert!(harness.query_by_label("Unsaved changes").is_some());

    harness.get_by_label("Discard").click();
    harness.run_ok();
    assert!(harness.query_by_label("Unsaved changes").is_none());
    assert_eq!(harness.get_by_label("Host").value().as_deref(), Some("db.dev.internal"));
}

#[test]
fn invalid_port_is_named_on_save() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    type_into(&mut harness, "Port", "x");
    harness.get_by_label("Save").click();
    harness.run_ok();
    assert!(harness.query_by_label("Port must be a number from 1 to 65535.").is_some());
    assert!(!fx.library_path().exists());
}

/// MySQL and MariaDB need a database, or every database's tables would be
/// in one list (decided 2026-11-13); PostgreSQL's default is the user's own.
#[test]
fn mysql_and_mariadb_name_their_database() {
    for driver in ["MySQL", "MariaDB"] {
        let fx = Fixture::new();
        let mut harness = fx.harness(Theme::Light);
        pick_driver(&mut harness, driver);
        harness.get_by_label("Save").click();
        harness.run_ok();
        assert!(harness.query_by_label("Database is required.").is_some(), "{driver}");
        assert!(!fx.library_path().exists(), "{driver}");
        type_into(&mut harness, "Database", "shop");
        harness.get_by_label("Save").click();
        harness.run_ok();
        assert!(fx.library_path().exists(), "{driver}");
        // The message went with the mistake.
        assert!(harness.query_by_label("Database is required.").is_none(), "{driver}");
    }
}

#[test]
fn prod_tag_explains_the_guard() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    harness.get_by_label("Prod").click();
    harness.run_ok();
    // In Staging's words: nothing it doesn't do (Safe Mode isn't built, SEC-5).
    let note = "Prod: writes on this connection will require confirmation before they run.";
    assert!(harness.query_by_label(note).is_some());
}

/// The mockup's library, with the SQLite file real so it can actually connect.
#[test]
fn render_screens() {
    let Some(out) = render_dir() else { return };
    let fx = Fixture::new();
    let shop = fx.dir.path().join("shop.sqlite3");
    sqlite_file(&shop);

    let mut mysql = server("app · mysql", Driver::Mysql, Environment::Dev, "db.dev.internal", "appdb");
    mysql.server.my_tls = MyTls::Required;
    let mut analytics = server(
        "analytics · postgres",
        Driver::Postgres,
        Environment::Staging,
        "pg.staging.internal",
        "analytics",
    );
    analytics.server.pg_ssl = PgSsl::VerifyFull;
    let mut pg = server("app · postgres", Driver::Postgres, Environment::Local, "localhost", "app");
    pg.server.user = "alice".into();
    // Not 5432: a real server may be listening there, and this render wants a refusal.
    pg.server.port = closed_port();
    fx.seed(&[
        pg,
        mysql,
        sqlite_connection("shop.sqlite", &shop),
        analytics,
        server("orders · mysql", Driver::Mysql, Environment::Prod, "mysql.prod.internal", "orders"),
    ]);

    for theme in [Theme::Light, Theme::Dark] {
        let mut harness = fx.harness(theme);
        let name = if theme == Theme::Light { "light" } else { "dark" };

        harness.get_by_label("shop.sqlite").click();
        harness.run_ok();
        harness.get_by_label("Test connection").click();
        wait_for(&mut harness, "Opened shop.sqlite3");
        harness.render().unwrap().save(out.join(format!("connect-sqlite-{name}.png"))).unwrap();

        harness.get_by_label("app · postgres").click();
        harness.run_ok();
        harness.get_by_label("Test connection").click();
        wait_for(&mut harness, "Connection refused");
        harness.render().unwrap().save(out.join(format!("connect-postgres-{name}.png"))).unwrap();

        harness.get_by_label("orders · mysql").click();
        harness.run_ok();
        harness.get_by_label("Connect over SSH").click();
        harness.run_ok();
        harness.render().unwrap().save(out.join(format!("connect-mysql-prod-{name}.png"))).unwrap();
    }
}

/// A wide window, so the bands either side of Connections' column show the
/// spark, at 2x.
#[test]
fn render_the_bands() {
    let Some(out) = render_dir() else { return };
    let fx = Fixture::new();
    fx.seed(&[server("app · postgres", Driver::Postgres, Environment::Staging, "localhost", "app")]);
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let mut harness = fx.harness_scaled(theme, 2.0);
        harness.set_size(egui::vec2(1600.0, 900.0));
        harness.run_ok();
        harness.render().unwrap().save(out.join(format!("connect-bands-{name}.png"))).unwrap();
    }
}

/// PostgreSQL's User asks for a name, and the form won't go on without one:
/// there's no default to stand in (2026-12-18; "postgres" showed before, and
/// the computer's login name went). A database it doesn't need: the user's own.
#[test]
fn an_empty_postgres_user_asks_for_a_name() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    assert!(painted(&harness).iter().any(|(text, ..)| text == "<your username>"));
    harness.get_by_label("Save").click();
    harness.run_ok();
    assert!(harness.query_by_label("User is required.").is_some());
    assert!(!fx.library_path().exists());
    type_into(&mut harness, "User", "postgres");
    harness.get_by_label("Save").click();
    harness.run_ok();
    assert!(fx.library_path().exists(), "saved without a database");
    assert!(harness.query_by_label("User is required.").is_none(), "the message went with the mistake");
}

/// The first launch on a new computer: the sample, the window at the size it
/// first opens at, on a Mac, at 2x; then a new PostgreSQL form, connected to
/// with User empty.
#[test]
fn render_a_first_launch() {
    let Some(out) = render_dir() else { return };
    let fx = Fixture::new();
    let (mut library, _) = Library::load(fx.library_path());
    ottosql::sample::add_shop(&mut library).unwrap();
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let mut harness = fx.harness_with(theme, OperatingSystem::Mac, 2.0);
        harness.set_size(egui::vec2(1200.0, 800.0));
        harness.run_ok();
        harness.render().unwrap().save(out.join(format!("connect-first-launch-{name}.png"))).unwrap();
        harness.get_by_label("New connection").click();
        harness.run_ok();
        harness.get_by_label("Connect").click();
        harness.run_ok();
        harness.render().unwrap().save(out.join(format!("connect-user-required-{name}.png"))).unwrap();
    }
}

/// The first launch, its sample not made, at 2x.
#[test]
fn render_a_sample_that_can_t_be_made() {
    let Some(out) = render_dir() else { return };
    let fx = Fixture::new();
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let mut harness = fx.harness_then(theme, OperatingSystem::Mac, 2.0, |app| {
            app.with_sample_failure(unopenable_sample())
        });
        harness.set_size(egui::vec2(1200.0, 800.0));
        harness.run_ok();
        harness.render().unwrap().save(out.join(format!("connect-sample-failed-{name}.png"))).unwrap();
    }
}

/// A form with SSH switched on, saved, as a connection to come back to.
fn saved_over_ssh(fx: &Fixture) -> App {
    let mut harness = fx.harness(Theme::Light);
    type_into(&mut harness, "User", "postgres");
    harness.get_by_label("Connect over SSH").click();
    harness.run_ok();
    set_text(&mut harness, "SSH host", "ssh.example.com");
    type_into(&mut harness, "SSH user", "otto");
    type_into(&mut harness, "Password", "the-database-password");
    type_into(&mut harness, "Password or key passphrase", "the-ssh-passphrase");
    harness.get_by_label("Save").click();
    harness.run_ok();
    harness
}

#[test]
fn ssh_says_ssh_and_nothing_else() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    harness.get_by_label("Connect over SSH").click();
    harness.run_ok();
    for field in ["SSH host", "SSH port", "SSH user", "Identity file", "Password or key passphrase"] {
        assert!(harness.query_by_label(field).is_some(), "{field}");
    }
    assert!(harness.query_by_label("Bastion host").is_none());

    // The user and the secret side by side, and the identity file the whole way across,
    // with its button to choose one.
    let rect = |label: &str| harness.get_by_label(label).rect();
    let (user, secret) = (rect("SSH user"), rect("Password or key passphrase"));
    let (identity, choose) = (rect("Identity file"), rect("Choose identity file"));
    assert_eq!(user.top(), secret.top());
    assert!(user.right() < secret.left());
    assert!(identity.top() > secret.bottom());
    assert_eq!(identity.left(), user.left());
    assert_eq!(choose.right().round(), secret.right().round());
    assert!(identity.right() <= choose.left());

    // A host is needed, and it says which.
    type_into(&mut harness, "User", "postgres");
    harness.get_by_label("Save").click();
    harness.run_ok();
    assert!(harness.query_by_label("SSH host is required when SSH is on.").is_some());
}

/// Two secrets, each under its own name, and neither in the connection list.
#[test]
fn an_ssh_secret_is_kept_apart_from_the_password() {
    let fx = Fixture::new();
    let harness = saved_over_ssh(&fx);
    drop(harness);

    let (library, _) = Library::load(fx.library_path());
    let saved = &library.connections()[0];
    assert!(saved.password_saved && saved.ssh.secret_saved);
    assert_eq!(fx.secrets.get(saved.id).unwrap().as_deref(), Some("the-database-password"));
    let ssh = ottosql::model::ssh_secret_id(saved.id);
    assert_eq!(fx.secrets.get(ssh).unwrap().as_deref(), Some("the-ssh-passphrase"));
    let list = std::fs::read_to_string(fx.library_path()).unwrap();
    assert!(!list.contains("the-ssh-passphrase") && !list.contains("the-database-password"));
}

#[test]
fn clearing_an_ssh_secret_forgets_it_and_deleting_forgets_both() {
    let fx = Fixture::new();
    let mut harness = saved_over_ssh(&fx);
    let (library, _) = Library::load(fx.library_path());
    let id = library.connections()[0].id;
    let ssh = ottosql::model::ssh_secret_id(id);

    // Typed and emptied, it's gone; the database's password stays.
    harness.get_by_label("Password or key passphrase").focus();
    harness.run_ok();
    harness.get_by_label("Password or key passphrase").type_text("x");
    harness.run_ok();
    harness.key_press(egui::Key::Backspace);
    harness.run_ok();
    harness.get_by_label("Save").click();
    harness.run_ok();
    assert_eq!(fx.secrets.get(ssh).unwrap(), None);
    assert!(fx.secrets.get(id).unwrap().is_some());
    let (library, _) = Library::load(fx.library_path());
    assert!(!library.connections()[0].ssh.secret_saved);
    drop(harness);

    // Deleting takes whatever's left of both.
    let fx = Fixture::new();
    let mut harness = saved_over_ssh(&fx);
    let (library, _) = Library::load(fx.library_path());
    let id = library.connections()[0].id;
    harness.get_by_label("localhost · postgres").click_secondary();
    harness.run_ok();
    harness.get_by_label("Delete…").click();
    harness.run_ok();
    harness.get_by_label("Delete").click();
    harness.run_ok();
    assert_eq!(fx.secrets.get(id).unwrap(), None);
    assert_eq!(fx.secrets.get(ottosql::model::ssh_secret_id(id)).unwrap(), None);
}

/// The room after a menu's widest item never takes it past 150 points: Open in new
/// window is nearly that long, so its menu is 150 wide, an item and the menu's 6-point
/// margins and border.
#[test]
fn a_connections_menu_stops_at_150_points() {
    let fx = Fixture::new();
    fx.seed(&[server("staging", Driver::Postgres, Environment::Dev, "localhost", "postgres")]);
    let mut harness = fx.harness(Theme::Light);
    harness.get_by_role_and_label(egui::accesskit::Role::ListBoxOption, "staging").click_secondary();
    harness.run_ok();
    let item = harness.get_by_label("Duplicate").rect();
    assert!((item.width() + 14.0 - 150.0).abs() < 0.5, "{item:?}");
}

/// Shortcut labels follow the platform: ⌘N and ↩ on macOS, Ctrl+N and Enter elsewhere.
#[test]
fn render_platform_labels() {
    let Some(out) = render_dir() else { return };
    let fx = Fixture::new();
    for (os, name) in [(OperatingSystem::Mac, "mac"), (OperatingSystem::Windows, "windows")] {
        let mut harness = fx.harness_on(Theme::Light, os);
        harness.render().unwrap().save(out.join(format!("labels-{name}.png"))).unwrap();
    }
}

/// The database dropdown, open, and the library at 2x: the marks are drawn,
/// so they should be sharp.
#[test]
fn render_driver_picker() {
    let Some(out) = render_dir() else { return };
    let fx = Fixture::new();
    fx.seed(&[
        server("app · postgres", Driver::Postgres, Environment::Local, "localhost", "app"),
        server("app · mysql", Driver::Mysql, Environment::Dev, "db.dev.internal", "appdb"),
        sqlite_connection("shop.sqlite", &fx.dir.path().join("shop.sqlite3")),
        server("catalog · mariadb", Driver::Mariadb, Environment::Dev, "maria.dev.internal", "catalog"),
        server("orders · mysql", Driver::Mysql, Environment::Prod, "mysql.prod.internal", "orders"),
    ]);
    for theme in [Theme::Light, Theme::Dark] {
        let mut harness = fx.harness_scaled(theme, 2.0);
        harness.get_by_label("Driver").click();
        harness.run_ok();
        let name = if theme == Theme::Light { "light" } else { "dark" };
        harness.render().unwrap().save(out.join(format!("driver-picker-{name}.png"))).unwrap();
    }
}

/// A MySQL 5.7, as far as it can be got with: it offers encryption, and has none of ours.
fn a_mysql_5_7() -> u16 {
    use std::io::{Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(mut client) = client else { continue };
            // What a server can do: here protocol 4.1, encryption and naming its sign-ins.
            let mut words = b"\x0a5.7.44-log\0\x01\0\0\0abcdefgh\0\x00\x8a\x2d\x02\0\x08\0\x15".to_vec();
            words.extend([[0; 10].as_slice(), b"ijklmnopqrst\0mysql_native_password\0"].concat());
            let _ = client.write_all(&[&[words.len() as u8, 0, 0, 0], words.as_slice()].concat());
            // Asked for encryption, then told of the client's kinds: none will do.
            let mut asked = [0; 36];
            if client.read_exact(&mut asked).is_ok() && client.read(&mut [0; 4096]).is_ok() {
                let _ = client.write_all(&[0x15, 3, 3, 0, 2, 2, 40]);
            }
        }
    });
    port
}

/// Decided 2026-12-27 (CONN-19): not worked around, and said for what it is.
#[test]
fn a_server_too_old_says_so_on_the_form() {
    let fx = Fixture::new();
    let mut old = server("shop · mysql", Driver::Mysql, Environment::Local, "127.0.0.1", "shop");
    old.server.port = a_mysql_5_7();
    old.server.user = "root".into();
    fx.seed(&[old]);
    for (button, theme, name) in
        [("Test connection", Theme::Light, "light"), ("Connect", Theme::Dark, "dark")]
    {
        let mut harness = fx.harness_scaled(theme, 2.0);
        harness.get_by_label("shop · mysql").click();
        harness.run_ok();
        harness.get_by_label(button).click();
        wait_for(&mut harness, "This server is MySQL 5.7.44, which is too old for OttoSQL");
        assert!(harness.query_by_label_contains("It needs MySQL 8.0.16 or newer.").is_some(), "{button}");
        assert!(harness.query_by_label("Test connection").is_some(), "{button}: still the form");
        if let Some(out) = render_dir() {
            harness.render().unwrap().save(out.join(format!("connect-too-old-{name}.png"))).unwrap();
        }
    }
}

const NEON: &str = "postgresql://alex:kP4wXq7LmZ@ep-cool-darkness-a5b2-pooler.us-east-2.aws.neon.tech/neondb?sslmode=require&channel_binding=require";
const FILLED: &str = "Filled in from the URL ·";

fn paste(harness: &mut App, text: &str) {
    harness.event(egui::Event::Paste(text.to_owned()));
    harness.run_ok();
}

fn click(harness: &mut App, label: &str) {
    harness.get_by_label(label).click();
    harness.run_ok();
}

fn value(harness: &App, label: &str) -> String {
    harness.get_by_label(label).value().unwrap_or_default()
}

/// The environment picked, if one is.
fn environment(harness: &App) -> Option<&'static str> {
    use egui::accesskit::{Role, Toggled};
    let on = |name: &str| harness.get_by_role_and_label(Role::RadioButton, name).accesskit_node().toggled();
    ["Local", "Dev", "Staging", "Prod"].into_iter().find(|name| on(name) == Some(Toggled::True))
}

/// "Paste URL", on a new connection's form, opens a dialog whose box takes the
/// URL (design/paste-a-url.html, A with C's dialog). It fills the form in, says what it changed and
/// what it left out, and connects to nothing.
#[test]
fn a_url_pasted_in_the_dialog_fills_the_form_in() {
    let fx = Fixture::new();
    fx.seed(&[server("app · postgres", Driver::Postgres, Environment::Prod, "db.internal", "app")]);
    let mut harness = fx.harness(Theme::Light);
    assert!(harness.query_by_label("Paste URL").is_none(), "a saved connection's form has none");
    click(&mut harness, "New connection");
    click(&mut harness, "Paste URL");
    assert!(harness.query_by_label_contains("You can check everything before connecting.").is_some());
    paste(&mut harness, NEON);

    assert!(harness.query_by_label_contains("New connection from a URL").is_none(), "the dialog is gone");
    assert_eq!(value(&harness, "Host"), "ep-cool-darkness-a5b2.us-east-2.aws.neon.tech");
    assert_eq!(value(&harness, "Port"), "5432");
    assert_eq!(value(&harness, "User"), "alex");
    assert_eq!(value(&harness, "Database"), "neondb");
    assert_eq!(value(&harness, "SSL mode"), "require");
    assert!(harness.query_by_label(FILLED).is_some());
    assert!(harness.query_by_label("Paste URL").is_none(), "Undo is where it was");
    let pooler = "“-pooler” taken out of the host: OttoSQL connects to Neon directly.";
    assert!(harness.query_by_label(pooler).is_some());
    assert!(harness.query_by_label("Left out: channel_binding, which has no box here.").is_some());
    // A connection of its own: nothing saved, and the one selected before as it was.
    let (library, _) = Library::load(fx.library_path());
    assert_eq!(library.connections().len(), 1);
    assert_eq!(library.connections()[0].server.host, "db.internal");
    // The password is hidden, and nothing else on the screen says it.
    assert!(!painted(&harness).iter().any(|(text, ..)| text.contains("kP4wXq7LmZ")));

    click(&mut harness, "Undo");
    assert_eq!(value(&harness, "Host"), "localhost");
    assert_eq!(value(&harness, "User"), "");
    assert_eq!(environment(&harness), Some("Local"));
    assert!(harness.query_by_label(FILLED).is_none());
    assert!(harness.query_by_label("Paste URL").is_some());

    // A file's form has it too, and what was put in the form already stays.
    pick_driver(&mut harness, "SQLite");
    click(&mut harness, "Staging");
    click(&mut harness, "Paste URL");
    paste(&mut harness, "mysql://root:pw@db.example.com/shop");
    assert_eq!(
        (value(&harness, "Driver"), value(&harness, "Host")),
        ("MySQL".into(), "db.example.com".into())
    );
    assert_eq!(environment(&harness), Some("Staging"));
}

/// Cancel and Esc leave the form as it was.
#[test]
fn the_url_dialog_can_be_left() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    set_text(&mut harness, "Host", "db.internal");
    click(&mut harness, "Prod");
    for esc in [false, true] {
        click(&mut harness, "Paste URL");
        match esc {
            true => harness.key_press(egui::Key::Escape),
            false => harness.get_by_label("Cancel").click(),
        }
        harness.run_ok();
        assert!(harness.query_by_label_contains("You can check everything").is_none(), "esc: {esc}");
        assert_eq!(value(&harness, "Host"), "db.internal");
        assert_eq!(environment(&harness), Some("Prod"));
    }
}

/// What isn't a URL stays in the dialog's box, with why; and typing one there works too.
#[test]
fn the_url_dialog_says_what_it_can_t_read() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    click(&mut harness, "Paste URL");
    paste(&mut harness, "select * from customers\nwhere id = 1");
    assert!(harness.query_by_label("That isn't a database URL").is_some());
    assert_eq!(value(&harness, "New connection from a URL"), "select * from customers");
    // It's selected, so the next key replaces it.
    harness.key_press(egui::Key::Backspace);
    harness.run_ok();
    assert!(harness.query_by_label("That isn't a database URL").is_none());

    paste(&mut harness, "mongodb://sam:pw@h/app");
    assert!(harness.query_by_label("OttoSQL doesn't open MongoDB databases").is_some());
    harness.key_press(egui::Key::Backspace);
    harness.run_ok();

    // Nothing in the box: the button asks the clipboard, and says so when nothing comes.
    click(&mut harness, "Paste and fill in");
    wait_for(&mut harness, "There's nothing to paste yet: copy the URL first.");

    // Typed, with a piece of it pasted.
    harness.event(egui::Event::Text("mysql://ann:".into()));
    harness.run_ok();
    paste(&mut harness, "s3cret");
    harness.event(egui::Event::Text("@localhost/shop".into()));
    harness.run_ok();
    harness.key_press(egui::Key::Enter);
    harness.run_ok();
    assert_eq!(value(&harness, "Driver"), "MySQL");
    assert_eq!(value(&harness, "User"), "ann");
    assert_eq!(value(&harness, "Port"), "3306");
}

/// A server elsewhere may be production, so its environment isn't guessed: none
/// is picked, and nothing connects, tests or saves until one is.
#[test]
fn a_url_s_environment_has_to_be_picked() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    paste(&mut harness, &format!("postgres://ann:s3cret@db.invalid:{}/shop", closed_port()));
    assert_eq!(environment(&harness), None);
    assert!(harness.query_by_label("which is it?").is_some());
    for button in ["Connect", "Test connection", "Save"] {
        click(&mut harness, button);
        assert!(harness.query_by_label("Pick an environment").is_some(), "{button}");
        assert!(harness.query_by_label("Staging and Prod ask before anything is changed.").is_some());
        assert!(!fx.library_path().exists(), "{button}");
    }
    click(&mut harness, "Prod");
    assert!(harness.query_by_label("Pick an environment").is_none(), "the message goes once it's picked");
    assert!(harness.query_by_label("which is it?").is_none());
    click(&mut harness, "Save");
    let (library, _) = Library::load(fx.library_path());
    let saved = &library.connections()[0];
    assert_eq!((saved.environment, saved.server.host.as_str()), (Environment::Prod, "db.invalid"));
    assert_eq!(fx.secrets.get(saved.id).unwrap().as_deref(), Some("s3cret"));
    let text = std::fs::read_to_string(fx.library_path()).unwrap();
    assert!(!text.contains("s3cret"), "the password isn't in the connection list");
    assert!(harness.query_by_label(FILLED).is_none(), "nothing to undo once it's saved");
}

/// This computer's is Local, as every new connection; one picked by hand stays,
/// whatever is pasted after it.
#[test]
fn a_url_to_this_computer_is_local() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    let url = "DATABASE_URL=\"postgres://app:s3cret@localhost:5433/app_dev?sslmode=require\"";
    paste(&mut harness, url);
    assert_eq!(environment(&harness), Some("Local"));
    assert_eq!((value(&harness, "Port"), value(&harness, "SSL mode")), ("5433".into(), "require".into()));

    harness.get_by_label("Host").click();
    harness.run_ok();
    paste(&mut harness, "postgres://app:s3cret@db.example.com/app");
    assert_eq!(environment(&harness), None, "the second URL is elsewhere");
    assert_eq!(value(&harness, "SSL mode"), "prefer", "nothing of the first URL's stays");
    click(&mut harness, "Staging");
    harness.get_by_label("Host").click();
    harness.run_ok();
    paste(&mut harness, "postgres://app:s3cret@localhost/app");
    assert_eq!(environment(&harness), Some("Staging"));
    // Undo goes back to before the first.
    click(&mut harness, "Undo");
    assert_eq!((value(&harness, "Port"), value(&harness, "User")), ("5432".into(), String::new()));
    assert_eq!(environment(&harness), Some("Staging"), "picked by hand");
}

/// Pasted in Host, it fills in the connection on the form, a saved one too: its
/// name, environment and SSH stay, and nothing is saved until Save. Other text
/// goes in Host as it always has.
#[test]
fn a_url_pasted_in_host_fills_in_the_boxes() {
    let fx = Fixture::new();
    let mut config = server("Shop", Driver::Postgres, Environment::Prod, "old.internal", "shop");
    config.password_saved = true;
    fx.seed(std::slice::from_ref(&config));
    fx.secrets.set(config.id, "old-password").unwrap();
    let mut harness = fx.harness(Theme::Light);
    harness.get_by_label("Host").click();
    harness.run_ok();
    paste(&mut harness, "db-");
    assert!(value(&harness, "Host").contains("db-"), "ordinary text goes in");
    paste(&mut harness, "https://example.com");
    assert!(harness.query_by_label(FILLED).is_none());

    // Without a password, and elsewhere: the saved one isn't sent there.
    paste(&mut harness, "postgres://ann@new.example.com/shop2");
    assert_eq!(value(&harness, "Host"), "new.example.com");
    assert_eq!(value(&harness, "Database"), "shop2");
    assert_eq!(environment(&harness), Some("Prod"));
    assert!(harness.query_by_label("unsaved").is_some());
    let (library, _) = Library::load(fx.library_path());
    assert_eq!(library.connections(), [config.clone()], "nothing is saved yet");
    click(&mut harness, "Save");
    let (library, _) = Library::load(fx.library_path());
    let saved = &library.connections()[0];
    assert_eq!((saved.id, saved.name.as_str(), saved.environment), (config.id, "Shop", Environment::Prod));
    assert_eq!((saved.server.host.as_str(), saved.password_saved), ("new.example.com", false));
    assert_eq!(fx.secrets.get(config.id).unwrap(), None);
}

/// Supabase's has words where the password goes: the box waits for the real one.
#[test]
fn a_url_without_its_password_asks_for_it() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    paste(&mut harness, "postgresql://postgres:[YOUR-PASSWORD]@localhost:5432/postgres");
    let note = "[YOUR-PASSWORD] in the URL: type the real one";
    assert!(harness.query_by_label(note).is_some());
    for button in ["Connect", "Test connection"] {
        click(&mut harness, button);
        assert!(harness.query_by_label("The password is still missing").is_some(), "{button}");
        assert!(harness.query_by_label("The URL had [YOUR-PASSWORD] where it goes.").is_some());
        assert!(!fx.library_path().exists());
    }
    // Its box is the one in use, so typing goes there.
    harness.event(egui::Event::Text("s3cret".into()));
    harness.run_ok();
    assert!(harness.query_by_label(note).is_none());
    click(&mut harness, "Save");
    assert!(harness.query_by_label("The password is still missing").is_none());
    let (library, _) = Library::load(fx.library_path());
    assert_eq!(fx.secrets.get(library.connections()[0].id).unwrap().as_deref(), Some("s3cret"));
}

/// With no box in use, ⌘V starts a new connection from the URL, asking first
/// about edits it would lose. In another box a URL is only text.
#[test]
fn a_url_pasted_with_no_box_in_use() {
    let fx = Fixture::new();
    fx.seed(&[server("app · postgres", Driver::Postgres, Environment::Dev, "db.internal", "app")]);
    let mut harness = fx.harness(Theme::Light);
    paste(&mut harness, "just some text");
    assert_eq!(value(&harness, "Host"), "db.internal");
    paste(&mut harness, "redis://cache:6379");
    assert!(harness.query_by_label("OttoSQL doesn't open Redis databases").is_some());

    type_into(&mut harness, "Database", "_v2");
    paste(&mut harness, NEON);
    assert!(value(&harness, "Database").contains("neon.tech"), "a box in use takes it as text");
    assert!(harness.query_by_label(FILLED).is_none());

    harness.ctx.memory_mut(|m| m.surrender_focus(m.focused().unwrap()));
    paste(&mut harness, NEON);
    assert!(harness.query_by_label("Unsaved changes").is_some());
    click(&mut harness, "Cancel");
    assert_eq!(value(&harness, "Host"), "db.internal");
    paste(&mut harness, NEON);
    click(&mut harness, "Discard");
    assert_eq!(value(&harness, "User"), "alex");
    assert!(harness.query_by_label("app · postgres").is_some(), "the saved one is still in the list");
    assert!(harness.query_by_label("neondb · postgres").is_some(), "beside the new one");
}

/// A SQLite file's URL picks SQLite and the file, and opens; one that names no
/// file here says so until another is chosen.
#[test]
fn a_file_s_url_opens_it() {
    let fx = Fixture::new();
    let db = fx.dir.path().join("my shop.sqlite3");
    sqlite_file(&db);
    let mut harness = fx.harness(Theme::Light);
    paste(&mut harness, "DATABASE_URL=sqlite:///instance/no-such.db");
    let missing =
        "No such file: a URL's path often starts from its project's folder. Use Browse… to choose it.";
    assert_eq!(value(&harness, "Driver"), "SQLite");
    assert!(harness.query_by_label(missing).is_some());

    harness.get_by_label("Database file").click();
    harness.run_ok();
    let coded = db.display().to_string().replace(' ', "%20");
    paste(&mut harness, &format!("sqlite://{coded}"));
    assert_eq!(value(&harness, "Database file"), db.display().to_string());
    assert!(harness.query_by_label(missing).is_none());
    assert_eq!(environment(&harness), Some("Local"));
    click(&mut harness, "Test connection");
    wait_for(&mut harness, "Opened my shop.sqlite3");
}

/// Filling the form in moves none of its boxes, but for what's said over them.
#[test]
fn filling_in_from_a_url_moves_no_box() {
    let fx = Fixture::new();
    let mut harness = fx.harness(Theme::Light);
    let at = |h: &App| ["Host", "Password", "Timeout (s)"].map(|l| h.get_by_label(l).rect());
    let before = at(&harness);
    paste(&mut harness, "postgres://app:s3cret@localhost:5432/app_dev");
    assert!(harness.query_by_label(FILLED).is_some());
    assert_eq!(at(&harness), before);
}

/// The Paste URL button, its dialog and what it does to the form, at 2x.
#[test]
fn render_from_a_url() {
    let Some(out) = render_dir() else { return };
    let fx = Fixture::new();
    let (mut library, _) = Library::load(fx.library_path());
    ottosql::sample::add_shop(&mut library).unwrap();
    for (theme, name) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
        let save = |harness: &mut App, what: &str| {
            harness.render().unwrap().save(out.join(format!("from-url-{what}-{name}.png"))).unwrap();
        };
        let mut harness = fx.harness_with(theme, OperatingSystem::Mac, 2.0);
        harness.set_size(egui::vec2(1200.0, 800.0));
        harness.run_ok();
        click(&mut harness, "New connection");
        save(&mut harness, "button");
        click(&mut harness, "Paste URL");
        save(&mut harness, "dialog");
        paste(&mut harness, "mongodb+srv://sam:pw@cluster0.example.net/app");
        save(&mut harness, "not-read");
        click(&mut harness, "Cancel");
        paste(&mut harness, NEON);
        save(&mut harness, "neon");
        click(&mut harness, "Connect");
        save(&mut harness, "pick-an-environment");
        harness.get_by_label("Host").click();
        harness.run_ok();
        let supabase = "postgresql://postgres:[YOUR-PASSWORD]@db.abcdefghijklmnop.supabase.co:5432/postgres";
        paste(&mut harness, supabase);
        save(&mut harness, "supabase");
        harness.get_by_label("Host").click();
        harness.run_ok();
        paste(&mut harness, "sqlite:///instance/shop.db");
        save(&mut harness, "no-such-file");
    }
}
