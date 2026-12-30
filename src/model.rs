//! Saved connections, and the editable draft the connect form works on.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Driver {
    #[default]
    Postgres,
    Mysql,
    Mariadb,
    Sqlite,
    Duckdb,
    Clickhouse,
}

impl Driver {
    /// Those the form offers, in its order.
    pub const ALL: [Driver; 6] = [
        Driver::Postgres,
        Driver::Mysql,
        Driver::Mariadb,
        Driver::Sqlite,
        Driver::Duckdb,
        Driver::Clickhouse,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Driver::Postgres => "PostgreSQL",
            Driver::Mysql => "MySQL",
            Driver::Mariadb => "MariaDB",
            Driver::Sqlite => "SQLite",
            Driver::Duckdb => "DuckDB",
            Driver::Clickhouse => "ClickHouse",
        }
    }

    /// Lowercase name used when a connection name has to be made up.
    pub fn short(self) -> &'static str {
        match self {
            Driver::Postgres => "postgres",
            Driver::Mysql => "mysql",
            Driver::Mariadb => "mariadb",
            Driver::Sqlite => "sqlite",
            Driver::Duckdb => "duckdb",
            Driver::Clickhouse => "clickhouse",
        }
    }

    /// A database that's a file, picked rather than connected to: no host, user,
    /// SSL or SSH.
    pub fn is_file(self) -> bool {
        match self {
            Driver::Sqlite | Driver::Duckdb => true,
            Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Clickhouse => false,
        }
    }

    /// Whether the form asks for a user: PostgreSQL has none to stand in for an
    /// empty one; MySQL's and MariaDB's is root, which their box shows (2026-12-18), and
    /// ClickHouse's is `default`.
    fn needs_user(self) -> bool {
        match self {
            Driver::Postgres => true,
            Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Duckdb | Driver::Clickhouse => false,
        }
    }

    pub fn default_port(self) -> Option<u16> {
        match self {
            Driver::Postgres => Some(5432),
            Driver::Mysql | Driver::Mariadb => Some(3306),
            // Over HTTP; 8443 with TLS.
            Driver::Clickhouse => Some(8123),
            Driver::Sqlite | Driver::Duckdb => None,
        }
    }

    /// What the User box shows while it's empty: MySQL's and MariaDB's own
    /// default, which an empty box signs in as; PostgreSQL has none, so it
    /// asks for one, and the form won't go on without it (2026-12-18).
    pub fn user_hint(self) -> &'static str {
        match self {
            Driver::Postgres => "<your username>",
            Driver::Mysql | Driver::Mariadb => "root",
            Driver::Clickhouse => "default",
            Driver::Sqlite | Driver::Duckdb => "",
        }
    }
}

/// Where a connection points. Staging and prod are guarded: the workspace asks
/// before any write runs against them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Environment {
    #[default]
    Local,
    Dev,
    Staging,
    Prod,
}

impl Environment {
    pub const ALL: [Environment; 4] =
        [Environment::Local, Environment::Dev, Environment::Staging, Environment::Prod];

    pub fn label(self) -> &'static str {
        match self {
            Environment::Local => "Local",
            Environment::Dev => "Dev",
            Environment::Staging => "Staging",
            Environment::Prod => "Prod",
        }
    }

    pub fn is_guarded(self) -> bool {
        matches!(self, Environment::Staging | Environment::Prod)
    }

    pub fn note(self) -> Option<&'static str> {
        match self {
            Environment::Staging => {
                Some("Staging: writes on this connection will require confirmation before they run.")
            }
            // As Staging's: Prod asks the same, and Safe Mode isn't built (SEC-5;
            // until 2026-12-13 this promised it).
            Environment::Prod => {
                Some("Prod: writes on this connection will require confirmation before they run.")
            }
            Environment::Local | Environment::Dev => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PgSsl {
    Disable,
    #[default]
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl PgSsl {
    pub const ALL: [PgSsl; 5] =
        [PgSsl::Disable, PgSsl::Prefer, PgSsl::Require, PgSsl::VerifyCa, PgSsl::VerifyFull];

    pub fn label(self) -> &'static str {
        match self {
            PgSsl::Disable => "disable",
            PgSsl::Prefer => "prefer",
            PgSsl::Require => "require",
            PgSsl::VerifyCa => "verify-ca",
            PgSsl::VerifyFull => "verify-full",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MyTls {
    Disabled,
    #[default]
    Preferred,
    Required,
    VerifyCa,
    VerifyIdentity,
}

impl MyTls {
    pub const ALL: [MyTls; 5] =
        [MyTls::Disabled, MyTls::Preferred, MyTls::Required, MyTls::VerifyCa, MyTls::VerifyIdentity];

    pub fn label(self) -> &'static str {
        match self {
            MyTls::Disabled => "Disabled",
            MyTls::Preferred => "Preferred",
            MyTls::Required => "Required",
            MyTls::VerifyCa => "Verify CA",
            MyTls::VerifyIdentity => "Verify Identity",
        }
    }
}

/// ClickHouse's: an address there is `http` or `https`, so there's no asking which the server
/// would like (picked from design/clickhouse.html, 1A).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HttpTls {
    #[default]
    Off,
    On,
    /// On, whoever's certificate it is.
    Unchecked,
}

impl HttpTls {
    pub const ALL: [HttpTls; 3] = [HttpTls::Off, HttpTls::On, HttpTls::Unchecked];

    pub fn label(self) -> &'static str {
        match self {
            HttpTls::Off => "Off",
            HttpTls::On => "On",
            HttpTls::Unchecked => "On, certificate not checked",
        }
    }

    /// The port ClickHouse's servers have for it.
    pub fn port(self) -> u16 {
        match self {
            HttpTls::Off => 8123,
            HttpTls::On | HttpTls::Unchecked => 8443,
        }
    }
}

/// Whether `host` is one of ClickHouse Cloud's, which are only reached with TLS, and put a
/// service that isn't used to sleep.
pub fn is_clickhouse_cloud(host: &str) -> bool {
    host.trim().to_ascii_lowercase().ends_with(".clickhouse.cloud")
}

/// Socket settings shared by PostgreSQL, MySQL, MariaDB and ClickHouse.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerSettings {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: String,
    pub pg_ssl: PgSsl,
    pub my_tls: MyTls,
    pub http_tls: HttpTls,
    pub timeout_secs: u32,
}

impl Default for ServerSettings {
    fn default() -> Self {
        Self {
            host: "localhost".into(),
            port: 5432,
            user: String::new(),
            database: String::new(),
            pg_ssl: PgSsl::default(),
            my_tls: MyTls::default(),
            http_tls: HttpTls::default(),
            timeout_secs: 10,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileSettings {
    pub path: String,
    /// SQLite's box.
    pub read_only: bool,
    pub foreign_keys: bool,
    /// DuckDB's, the other way round and apart from SQLite's: a DuckDB file is opened
    /// read-only unless this says otherwise, as opened to change it no other program can
    /// even read it.
    pub allow_changes: bool,
}

impl Default for FileSettings {
    fn default() -> Self {
        Self { path: String::new(), read_only: false, foreign_keys: true, allow_changes: false }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SshSettings {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity_file: String,
    /// Whether a password or key passphrase is stored, under [`ssh_secret_id`].
    pub secret_saved: bool,
    /// The fingerprint of the server's key, once it's been trusted here.
    pub trusted_key: String,
}

/// Where a connection's SSH password or key passphrase is stored, beside its
/// database password.
pub fn ssh_secret_id(connection: Uuid) -> Uuid {
    Uuid::new_v5(&connection, b"ssh")
}

impl Default for SshSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: 22,
            user: String::new(),
            identity_file: String::new(),
            secret_saved: false,
            trusted_key: String::new(),
        }
    }
}

/// A connection as stored in `connections.json`. The password is never part of
/// it; `password_saved` only records that the app's secret store holds one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub id: Uuid,
    pub name: String,
    pub driver: Driver,
    #[serde(default)]
    pub environment: Environment,
    #[serde(default)]
    pub server: ServerSettings,
    #[serde(default)]
    pub file: FileSettings,
    #[serde(default)]
    pub ssh: SshSettings,
    #[serde(default)]
    pub password_saved: bool,
}

impl ConnectionConfig {
    /// Whether it's opened so that nothing can be changed (CONN-16): a file whose
    /// Read-only box is ticked. A server's connection may still carry the box
    /// from when it was a file's, where it means nothing.
    pub fn opens_read_only(&self) -> bool {
        match self.driver {
            Driver::Sqlite => self.file.read_only,
            Driver::Duckdb => !self.file.allow_changes,
            Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Clickhouse => false,
        }
    }

    /// The mono line under the name in the library: `host:port/db` or the file path.
    pub fn target_label(&self) -> String {
        match self.driver {
            Driver::Sqlite | Driver::Duckdb => abbreviate_home(&self.file.path),
            Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Clickhouse => {
                let s = &self.server;
                if s.database.is_empty() {
                    format!("{}:{}", s.host, s.port)
                } else {
                    format!("{}:{}/{}", s.host, s.port, s.database)
                }
            }
        }
    }

    /// The database on the server it names; None for a file, which is its
    /// database, or when it names none.
    pub fn server_database(&self) -> Option<&str> {
        match self.driver {
            Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Clickhouse => {
                Some(self.server.database.as_str()).filter(|d| !d.is_empty())
            }
            Driver::Sqlite | Driver::Duckdb => None,
        }
    }

    /// The database connecting puts it on, as far as its settings tell:
    /// PostgreSQL's default is the user's name.
    pub fn opens_on(&self) -> Option<&str> {
        self.server_database().or(match self.driver {
            Driver::Postgres => Some(self.server.user.as_str()).filter(|u| !u.is_empty()),
            Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Duckdb | Driver::Clickhouse => None,
        })
    }
}

/// Which form field a validation message belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Host,
    Port,
    User,
    Password,
    Database,
    Timeout,
    Path,
    SshHost,
    SshPort,
    Environment,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Invalid {
    pub field: Field,
    pub message: String,
    /// The line under it, where more needs saying.
    pub hint: Option<String>,
}

impl Invalid {
    fn new(field: Field, message: &str) -> Self {
        Self { field, message: message.to_owned(), hint: None }
    }
}

/// The connect form's state. Numbers stay as text until validated so a
/// half-typed port never gets clamped or rejected mid-keystroke.
#[derive(Clone, Debug, PartialEq)]
pub struct Draft {
    pub id: Uuid,
    pub name: String,
    pub driver: Driver,
    /// `None` once it's filled in from a URL that leaves it to be picked
    /// ([`Draft::likely_environment`]).
    pub environment: Option<Environment>,
    pub host: String,
    pub port: String,
    pub user: String,
    /// `None` keeps whatever password the app holds; `Some` replaces it on save.
    pub password: Option<String>,
    pub database: String,
    pub pg_ssl: PgSsl,
    pub my_tls: MyTls,
    pub http_tls: HttpTls,
    pub timeout: String,
    pub path: String,
    pub read_only: bool,
    pub foreign_keys: bool,
    pub allow_changes: bool,
    pub ssh_enabled: bool,
    pub ssh_host: String,
    pub ssh_port: String,
    pub ssh_user: String,
    pub ssh_identity: String,
    /// Typed in the form; `None` until then, as for the password.
    pub ssh_secret: Option<String>,
    pub ssh_secret_saved: bool,
    pub ssh_trusted_key: String,
}

impl Draft {
    pub fn new() -> Self {
        let config = ConnectionConfig {
            id: Uuid::new_v4(),
            name: String::new(),
            driver: Driver::default(),
            environment: Environment::default(),
            server: ServerSettings::default(),
            file: FileSettings::default(),
            ssh: SshSettings::default(),
            password_saved: false,
        };
        Self::from_config(&config)
    }

    pub fn from_config(c: &ConnectionConfig) -> Self {
        Self {
            id: c.id,
            name: c.name.clone(),
            driver: c.driver,
            environment: Some(c.environment),
            host: c.server.host.clone(),
            port: c.server.port.to_string(),
            user: c.server.user.clone(),
            password: None,
            database: c.server.database.clone(),
            pg_ssl: c.server.pg_ssl,
            my_tls: c.server.my_tls,
            http_tls: c.server.http_tls,
            timeout: c.server.timeout_secs.to_string(),
            path: c.file.path.clone(),
            read_only: c.file.read_only,
            foreign_keys: c.file.foreign_keys,
            allow_changes: c.file.allow_changes,
            ssh_enabled: c.ssh.enabled,
            ssh_host: c.ssh.host.clone(),
            ssh_port: c.ssh.port.to_string(),
            ssh_user: c.ssh.user.clone(),
            ssh_identity: c.ssh.identity_file.clone(),
            ssh_secret: None,
            ssh_secret_saved: c.ssh.secret_saved,
            ssh_trusted_key: c.ssh.trusted_key.clone(),
        }
    }

    /// Switch drivers, carrying the port along when it was still the old default.
    pub fn set_driver(&mut self, driver: Driver) {
        let old_default = self.usual_port(self.driver).map(|p| p.to_string());
        let port = self.port.trim();
        if (port.is_empty() || old_default.as_deref() == Some(port))
            && let Some(p) = self.usual_port(driver)
        {
            self.port = p.to_string();
        }
        self.driver = driver;
    }

    /// The port a database's servers have as it's set up here: ClickHouse has one for TLS and
    /// one without.
    pub fn usual_port(&self, driver: Driver) -> Option<u16> {
        match driver {
            Driver::Clickhouse => Some(self.http_tls.port()),
            Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Duckdb => {
                driver.default_port()
            }
        }
    }

    /// Turns ClickHouse's TLS on or off, and takes the port along while it's one of the
    /// server's two own (design/clickhouse.html).
    pub fn set_http_tls(&mut self, tls: HttpTls) {
        let port = self.port.trim();
        if port.is_empty() || HttpTls::ALL.iter().any(|t| t.port().to_string() == port) {
            self.port = tls.port().to_string();
        }
        self.http_tls = tls;
    }

    /// The Port box was typed in: 8443 is there for TLS alone.
    pub fn port_typed(&mut self) {
        if self.driver == Driver::Clickhouse
            && self.http_tls == HttpTls::Off
            && self.port.trim() == HttpTls::On.port().to_string()
        {
            self.http_tls = HttpTls::On;
        }
    }

    /// The Host box was typed in: ClickHouse Cloud takes nothing without TLS.
    pub fn host_typed(&mut self) {
        if self.driver == Driver::Clickhouse
            && self.http_tls == HttpTls::Off
            && is_clickhouse_cloud(&self.host)
        {
            self.set_http_tls(HttpTls::On);
        }
    }

    /// Whether the port is one of ClickHouse's other protocol, which its own programs use.
    pub fn is_native_port(&self) -> bool {
        self.driver == Driver::Clickhouse && matches!(self.port.trim(), "9000" | "9440")
    }

    /// Whether the password could be read on its way: ClickHouse's goes with every question, as
    /// it is, and over SSH it's hidden as far as the SSH server.
    pub fn sends_password_openly(&self) -> bool {
        self.driver == Driver::Clickhouse
            && self.http_tls == HttpTls::Off
            && !self.ssh_enabled
            && !self.host.trim().is_empty()
            && !crate::from_url::is_this_computer(&self.host)
    }

    /// The typed name, or one derived from where the connection points.
    pub fn effective_name(&self) -> String {
        let name = self.name.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
        match self.driver {
            Driver::Sqlite | Driver::Duckdb => Path::new(self.path.trim())
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.driver.short().into()),
            Driver::Postgres | Driver::Mysql | Driver::Mariadb | Driver::Clickhouse => {
                let base =
                    if self.database.trim().is_empty() { self.host.trim() } else { self.database.trim() };
                let base = if base.is_empty() { "untitled" } else { base };
                format!("{base} · {}", self.driver.short())
            }
        }
    }

    pub fn to_config(&self, password_saved: bool) -> Result<ConnectionConfig, Invalid> {
        let server_based = !self.driver.is_file();
        let parse_port = |text: &str, field| {
            text.trim()
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| Invalid::new(field, "Port must be a number from 1 to 65535."))
        };

        let mut server = ServerSettings {
            host: self.host.trim().to_owned(),
            port: self.driver.default_port().unwrap_or(5432),
            user: self.user.trim().to_owned(),
            database: self.database.trim().to_owned(),
            pg_ssl: self.pg_ssl,
            my_tls: self.my_tls,
            http_tls: self.http_tls,
            timeout_secs: 10,
        };
        let mut ssh = SshSettings {
            enabled: self.ssh_enabled,
            host: self.ssh_host.trim().to_owned(),
            port: 22,
            user: self.ssh_user.trim().to_owned(),
            identity_file: self.ssh_identity.trim().to_owned(),
            secret_saved: match &self.ssh_secret {
                Some(secret) => !secret.is_empty(),
                None => self.ssh_secret_saved,
            },
            trusted_key: self.ssh_trusted_key.clone(),
        };

        if server_based {
            if server.host.is_empty() {
                return Err(Invalid::new(Field::Host, "Host is required."));
            }
            server.port = parse_port(&self.port, Field::Port)?;
            if self.driver.needs_user() && server.user.is_empty() {
                return Err(Invalid::new(Field::User, "User is required."));
            }
            // MySQL and MariaDB with none would put every database's tables in one
            // list; PostgreSQL's and ClickHouse's default is the user's own (decided
            // 2026-11-13).
            let needs_database = match self.driver {
                Driver::Mysql | Driver::Mariadb => true,
                Driver::Postgres | Driver::Sqlite | Driver::Duckdb | Driver::Clickhouse => false,
            };
            if needs_database && server.database.is_empty() {
                return Err(Invalid::new(Field::Database, "Database is required."));
            }
            server.timeout_secs =
                self.timeout.trim().parse::<u32>().ok().filter(|t| (1..=300).contains(t)).ok_or_else(
                    || Invalid::new(Field::Timeout, "Timeout must be between 1 and 300 seconds."),
                )?;
            if ssh.enabled {
                if ssh.host.is_empty() {
                    return Err(Invalid::new(Field::SshHost, "SSH host is required when SSH is on."));
                }
                ssh.port = parse_port(&self.ssh_port, Field::SshPort)?;
            }
        } else if self.path.trim().is_empty() {
            return Err(Invalid::new(Field::Path, "Choose a database file."));
        }
        let Some(environment) = self.environment else {
            return Err(Invalid {
                hint: Some("Staging and Prod ask before anything is changed.".to_owned()),
                ..Invalid::new(Field::Environment, "Pick an environment")
            });
        };

        // Fields that don't apply to the current driver keep their last good
        // value so switching drivers back and forth loses nothing.
        if !server_based {
            server.port = self.port.trim().parse().unwrap_or(server.port);
            server.timeout_secs = self.timeout.trim().parse().unwrap_or(server.timeout_secs);
        }
        if !ssh.enabled {
            ssh.port = self.ssh_port.trim().parse().unwrap_or(22);
        }

        Ok(ConnectionConfig {
            id: self.id,
            name: self.effective_name(),
            driver: self.driver,
            environment,
            server,
            file: FileSettings {
                path: self.path.trim().to_owned(),
                read_only: self.read_only,
                foreign_keys: self.foreign_keys,
                allow_changes: self.allow_changes,
            },
            ssh,
            password_saved: match &self.password {
                Some(p) => !p.is_empty(),
                None => password_saved,
            },
        })
    }
}

impl Default for Draft {
    fn default() -> Self {
        Self::new()
    }
}

pub fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), directories::BaseDirs::new()) {
        (Some(rest), Some(dirs)) => dirs.home_dir().join(rest),
        _ => PathBuf::from(path),
    }
}

pub fn abbreviate_home(path: &str) -> String {
    if let Some(dirs) = directories::BaseDirs::new()
        && let Ok(rest) = Path::new(path).strip_prefix(dirs.home_dir())
    {
        return format!("~/{}", rest.display());
    }
    path.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_round_trips_through_config() {
        let mut d = Draft::new();
        d.name = "app".into();
        d.user = "app".into();
        d.database = "app".into();
        d.environment = Some(Environment::Prod);
        let cfg = d.to_config(false).unwrap();
        assert_eq!(Draft::from_config(&cfg), d);
    }

    #[test]
    fn switching_driver_moves_a_default_port_but_keeps_a_custom_one() {
        let mut d = Draft::new();
        d.set_driver(Driver::Mysql);
        assert_eq!(d.port, "3306");
        d.port = "6033".into();
        d.set_driver(Driver::Postgres);
        assert_eq!(d.port, "6033");
    }

    /// ClickHouse has a port for TLS and one without: which it is and the port go together,
    /// unless the port's one of somebody's own.
    #[test]
    fn clickhouse_s_port_goes_with_its_tls() {
        let mut d = Draft::new();
        d.set_driver(Driver::Clickhouse);
        assert_eq!((d.port.as_str(), d.http_tls), ("8123", HttpTls::Off));
        for (tls, port) in [(HttpTls::On, "8443"), (HttpTls::Unchecked, "8443"), (HttpTls::Off, "8123")] {
            d.set_http_tls(tls);
            assert_eq!((d.port.as_str(), d.http_tls), (port, tls));
        }
        d.port = "18123".into();
        d.set_http_tls(HttpTls::On);
        assert_eq!(d.port, "18123");
        // Typed, the port says which it is; 8123 doesn't, as a proxy with TLS may have it.
        d.http_tls = HttpTls::Off;
        for (typed, tls) in [("844", HttpTls::Off), ("8443", HttpTls::On), ("8123", HttpTls::On)] {
            d.port = typed.into();
            d.port_typed();
            assert_eq!(d.http_tls, tls, "{typed}");
        }
        // Its other port is as much a default as the first, and comes back with it.
        d.port = "8443".into();
        d.set_driver(Driver::Mysql);
        assert_eq!(d.port, "3306");
        d.set_driver(Driver::Clickhouse);
        assert_eq!((d.port.as_str(), d.http_tls), ("8443", HttpTls::On));
        // The others have none of it.
        d.set_driver(Driver::Postgres);
        (d.port, d.http_tls) = ("8443".into(), HttpTls::Off);
        d.port_typed();
        assert_eq!(d.http_tls, HttpTls::Off);
    }

    #[test]
    fn a_clickhouse_cloud_host_turns_tls_on() {
        let mut d = Draft::new();
        d.set_driver(Driver::Clickhouse);
        for (host, on) in [
            ("db.example.com", false),
            ("clickhouse.cloud.example.com", false),
            ("ab12.eu-west-1.aws.clickhouse.clou", false),
            (" AB12.eu-west-1.aws.ClickHouse.cloud ", true),
        ] {
            d.set_http_tls(HttpTls::Off);
            d.host = host.into();
            d.host_typed();
            let want = if on { ("8443", HttpTls::On) } else { ("8123", HttpTls::Off) };
            assert_eq!((d.port.as_str(), d.http_tls), want, "{host}");
        }
        // Not checking its certificate is somebody's own choice, and stays.
        d.set_http_tls(HttpTls::Unchecked);
        d.host_typed();
        assert_eq!(d.http_tls, HttpTls::Unchecked);
    }

    #[test]
    fn a_password_sent_openly_is_known() {
        let mut d = Draft::new();
        d.set_driver(Driver::Clickhouse);
        for (host, openly) in [
            ("", false),
            ("localhost", false),
            ("127.0.0.1", false),
            ("::1", false),
            ("[::1]", false),
            ("192.168.1.7", true),
            ("clickhouse.internal", true),
        ] {
            d.host = host.into();
            assert_eq!(d.sends_password_openly(), openly, "{host}");
        }
        d.ssh_enabled = true;
        assert!(!d.sends_password_openly(), "it's the tunnel's to hide");
        d.ssh_enabled = false;
        d.http_tls = HttpTls::Unchecked;
        assert!(!d.sends_password_openly());
        d.http_tls = HttpTls::Off;
        d.set_driver(Driver::Mysql);
        assert!(!d.sends_password_openly());
    }

    #[test]
    fn a_clickhouse_connection_needs_no_more_than_a_host() {
        let mut d = Draft::new();
        d.set_driver(Driver::Clickhouse);
        let cfg = d.to_config(false).unwrap();
        assert_eq!((cfg.server.user.as_str(), cfg.server.database.as_str()), ("", ""));
        assert_eq!((cfg.name.as_str(), cfg.opens_on()), ("localhost · clickhouse", None));
        d.set_http_tls(HttpTls::Unchecked);
        d.database = "analytics".into();
        let cfg = d.to_config(false).unwrap();
        assert_eq!(cfg.target_label(), "localhost:8443/analytics");
        let saved = serde_json::to_value(&cfg).unwrap();
        assert_eq!(
            (&saved["driver"], &saved["server"]["http_tls"]),
            (&"clickhouse".into(), &"unchecked".into())
        );
        assert_eq!(serde_json::from_value::<ConnectionConfig>(saved).unwrap(), cfg);
        assert_eq!(Draft::from_config(&cfg).to_config(false).unwrap(), cfg);
    }

    #[test]
    fn mariadb_is_a_driver_of_its_own_with_mysql_s_settings() {
        let mut d = Draft::new();
        d.set_driver(Driver::Mysql);
        d.port = "3307".into();
        d.set_driver(Driver::Mariadb);
        assert_eq!(d.port, "3307");
        d.database = "catalog".into();
        let cfg = d.to_config(false).unwrap();
        assert_eq!(cfg.name, "catalog · mariadb");
        let saved = serde_json::to_value(&cfg).unwrap();
        assert_eq!(saved["driver"], "mariadb");
        assert_eq!(serde_json::from_value::<ConnectionConfig>(saved).unwrap(), cfg);
    }

    #[test]
    fn validation_names_the_offending_field() {
        let mut d = Draft::new();
        d.port = "99999".into();
        assert_eq!(d.to_config(false).unwrap_err().field, Field::Port);
        d.port = "5432".into();
        assert_eq!(d.to_config(false).unwrap_err().field, Field::User, "PostgreSQL has none to stand in");
        d.user = "app".into();
        d.timeout = "0".into();
        assert_eq!(d.to_config(false).unwrap_err().field, Field::Timeout);
        d.timeout = "10".into();
        d.ssh_enabled = true;
        assert_eq!(d.to_config(false).unwrap_err().field, Field::SshHost);
        d.set_driver(Driver::Sqlite);
        assert_eq!(d.to_config(false).unwrap_err().field, Field::Path);
    }

    #[test]
    fn sqlite_draft_ignores_server_fields() {
        let mut d = Draft::new();
        d.set_driver(Driver::Sqlite);
        d.path = "/tmp/shop.sqlite3".into();
        d.host.clear();
        d.port = "junk".into();
        let cfg = d.to_config(false).unwrap();
        assert_eq!(cfg.name, "shop.sqlite3");
    }

    /// DuckDB's setting is apart from SQLite's box, a file is read-only unless it says
    /// otherwise, and what's saved without it, or by a hand that left it out, is too.
    #[test]
    fn a_duckdb_file_is_read_only_unless_it_s_said_otherwise() {
        let mut d = Draft::new();
        d.path = "~/sales.duckdb".into();
        d.user = "alice".into();
        for box_ticked in [false, true] {
            d.read_only = box_ticked;
            d.set_driver(Driver::Duckdb);
            let duck = d.to_config(false).unwrap();
            assert_eq!(duck.name, "sales.duckdb");
            assert!(duck.opens_read_only());
            d.set_driver(Driver::Sqlite);
            assert_eq!(d.to_config(false).unwrap().opens_read_only(), box_ticked);
            d.set_driver(Driver::Postgres);
            assert!(!d.to_config(false).unwrap().opens_read_only(), "a server's never is");
        }
        d.set_driver(Driver::Duckdb);
        let mut saved = serde_json::to_value(d.to_config(false).unwrap()).unwrap();
        let read = |v: &serde_json::Value| serde_json::from_value::<ConnectionConfig>(v.clone()).unwrap();
        assert!(read(&saved).opens_read_only());
        saved["file"].as_object_mut().unwrap().remove("allow_changes").expect("it's kept");
        assert!(read(&saved).opens_read_only());
        saved["file"]["allow_changes"] = true.into();
        let changing = read(&saved);
        assert!(!changing.opens_read_only());
        assert_eq!(Draft::from_config(&changing).to_config(false).unwrap().file, changing.file);
    }

    #[test]
    fn the_database_a_connection_opens_on() {
        let mut d = Draft::new();
        // PostgreSQL's default is the user's database.
        d.user = "alice".into();
        let pg = d.to_config(false).unwrap();
        assert_eq!((pg.server_database(), pg.opens_on()), (None, Some("alice")));
        d.database = "analytics".into();
        let pg = d.to_config(false).unwrap();
        assert_eq!((pg.server_database(), pg.opens_on()), (Some("analytics"), Some("analytics")));
        // MySQL and MariaDB name theirs; SQLite's file is its database.
        for driver in [Driver::Mysql, Driver::Mariadb] {
            d.set_driver(driver);
            d.database.clear();
            assert_eq!(d.to_config(false).unwrap_err().field, Field::Database);
            d.database = "shop".into();
            assert_eq!(d.to_config(false).unwrap().opens_on(), Some("shop"));
        }
        d.set_driver(Driver::Sqlite);
        d.path = "/tmp/shop.sqlite3".into();
        assert_eq!(d.to_config(false).unwrap().opens_on(), None);
    }

    #[test]
    fn names_are_derived_when_left_empty() {
        let mut d = Draft::new();
        assert_eq!(d.effective_name(), "localhost · postgres");
        d.database = "analytics".into();
        assert_eq!(d.effective_name(), "analytics · postgres");
    }

    #[test]
    fn password_saved_tracks_edits() {
        let mut d = Draft::new();
        d.user = "app".into();
        assert!(d.to_config(true).unwrap().password_saved);
        d.password = Some(String::new());
        assert!(!d.to_config(true).unwrap().password_saved);
        d.password = Some("hunter2".into());
        assert!(d.to_config(false).unwrap().password_saved);
    }
}
