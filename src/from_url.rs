//! Reads a database's URL, `postgres://user:password@host/database` and its
//! like, into the connection form's boxes (CONN-20). The URL may be inside a
//! line of `.env`, a `psql` command or a `jdbc:` address, as services and
//! projects write them. Nothing here says what a password is: not a message,
//! not a note, not `Debug`.

use crate::model::{Draft, Driver, Environment, HttpTls, MyTls, PgSsl, is_clickhouse_cloud};

/// What a URL says, box by box. `None` is what it doesn't mention.
pub struct FromUrl {
    driver: Driver,
    host: String,
    port: Option<String>,
    user: Option<String>,
    password: Option<String>,
    database: String,
    tls: Option<Tls>,
    timeout: Option<u32>,
    /// The file, for SQLite and DuckDB.
    path: String,
    read_only: bool,
    /// What stands where the password goes, when it's words for one:
    /// `[YOUR-PASSWORD]`, or stars.
    pub missing_password: Option<String>,
    /// Neon's "-pooler" was taken out of the host.
    pub direct: bool,
    /// How many servers it names; only the first is used.
    pub servers: usize,
    /// The port it had, of ClickHouse's other protocol, and is put in the box as the one
    /// that's used here.
    pub native_port: Option<String>,
    /// It says to take any certificate.
    pub unchecked: bool,
    /// Its settings that the form has no box for, by name.
    pub left_out: Vec<String>,
}

/// Why a text gave nothing to fill in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotRead {
    NotAUrl,
    /// Another database's, by its name.
    Other(&'static str),
    /// It goes through an SSH server, `postgresql+ssh://…`.
    OverSsh,
}

impl NotRead {
    /// What the form says, and the line under it.
    pub fn says(self) -> (String, &'static str) {
        match self {
            NotRead::NotAUrl => (
                "That isn't a database URL".to_owned(),
                "One looks like postgres://user:password@host/database.",
            ),
            NotRead::Other(name) => (
                format!("OttoSQL doesn't open {name} databases"),
                "It opens PostgreSQL, MySQL, MariaDB, SQLite, DuckDB and ClickHouse.",
            ),
            NotRead::OverSsh => (
                "This URL goes through an SSH server".to_owned(),
                "Paste the database's own URL, then fill in the SSH server under Connect over SSH.",
            ),
        }
    }
}

/// How well the connection has to be encrypted, weakest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tls {
    Off,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl Tls {
    /// PostgreSQL's words, MySQL's, and those of the libraries that use neither.
    fn of(value: &str) -> Option<Self> {
        let word: String =
            value.chars().filter(|c| !matches!(c, '-' | '_')).flat_map(char::to_lowercase).collect();
        Some(match word.as_str() {
            "disable" | "disabled" | "false" | "0" => Tls::Off,
            "allow" | "prefer" | "preferred" => Tls::Prefer,
            "require" | "required" | "noverify" | "true" | "1" => Tls::Require,
            "verifyca" => Tls::VerifyCa,
            "verifyfull" | "verifyidentity" | "strict" => Tls::VerifyFull,
            _ => return None,
        })
    }

    fn postgres(self) -> PgSsl {
        match self {
            Tls::Off => PgSsl::Disable,
            Tls::Prefer => PgSsl::Prefer,
            Tls::Require => PgSsl::Require,
            Tls::VerifyCa => PgSsl::VerifyCa,
            Tls::VerifyFull => PgSsl::VerifyFull,
        }
    }

    /// ClickHouse's ports are for TLS or not, so there's no asking which it would like.
    fn http(self) -> HttpTls {
        match self {
            Tls::Off | Tls::Prefer => HttpTls::Off,
            // To leave the certificate unchecked is for whoever's connecting to say.
            Tls::Require | Tls::VerifyCa | Tls::VerifyFull => HttpTls::On,
        }
    }

    fn mysql(self) -> MyTls {
        match self {
            Tls::Off => MyTls::Disabled,
            Tls::Prefer => MyTls::Preferred,
            Tls::Require => MyTls::Required,
            Tls::VerifyCa => MyTls::VerifyCa,
            Tls::VerifyFull => MyTls::VerifyIdentity,
        }
    }
}

/// The database a URL's first word names, as PostgreSQL's own tools and the
/// libraries around it write it.
fn driver_of(scheme: &str) -> Option<Driver> {
    Some(match scheme {
        "postgres" | "postgresql" | "pgsql" | "psql" | "postgis" => Driver::Postgres,
        "mysql" | "mysql2" => Driver::Mysql,
        "mariadb" => Driver::Mariadb,
        "sqlite" | "sqlite3" => Driver::Sqlite,
        "duckdb" => Driver::Duckdb,
        "clickhouse" | "clickhousedb" | "clickhouses" | "ch" => Driver::Clickhouse,
        _ => return None,
    })
}

/// The databases whose URLs people may well paste, and OttoSQL can't open.
fn other_database(scheme: &str) -> Option<&'static str> {
    Some(match scheme {
        "mongodb" => "MongoDB",
        "redis" | "rediss" | "valkey" => "Redis",
        "sqlserver" | "mssql" => "SQL Server",
        "oracle" => "Oracle",
        "snowflake" => "Snowflake",
        "bigquery" => "BigQuery",
        "cassandra" => "Cassandra",
        "libsql" => "Turso",
        _ => return None,
    })
}

/// The first URL in `text` of a database OttoSQL opens. Lines commented out,
/// as `.env` files have them, count only when there's no other.
pub fn read(text: &str) -> Result<FromUrl, NotRead> {
    // What copying from a web page can bring along unseen.
    let text = text.replace(['\u{200b}', '\u{2060}', '\u{feff}'], "");
    let commented = |line: &&str| line.trim_start().starts_with(['#', ';']);
    let lines = || text.lines();
    let mut problem = NotRead::NotAUrl;
    for line in lines().filter(|l| !commented(l)).chain(lines().filter(commented)) {
        match read_line(line) {
            Ok(url) => return Ok(url),
            Err(NotRead::NotAUrl) => {}
            // The first thing recognised is what's said, if nothing can be read.
            Err(other) if problem == NotRead::NotAUrl => problem = other,
            Err(_) => {}
        }
    }
    Err(problem)
}

fn read_line(line: &str) -> Result<FromUrl, NotRead> {
    let mut problem = NotRead::NotAUrl;
    for (colon, _) in line.match_indices(':') {
        let before = &line[..colon];
        let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-');
        let start = before.trim_end_matches(word).len();
        let scheme = before[start..].to_ascii_lowercase();
        // `postgresql+psycopg2`: the library that opens it, which says nothing here.
        let (name, library) = scheme.split_once('+').unwrap_or((&scheme, ""));
        let rest = &line[colon + 1..];
        let slashes = rest.starts_with("//");
        let jdbc = before[..start].to_ascii_lowercase().ends_with("jdbc:");
        let Some(driver) = driver_of(name) else {
            // ClickHouse Cloud gives its services' addresses, as a web page's.
            if slashes && let Some(url) = clickhouse_page(name, rest, before, start) {
                return Ok(url);
            }
            if let Some(other) = other_database(name).filter(|_| slashes || jdbc)
                && problem == NotRead::NotAUrl
            {
                problem = NotRead::Other(other);
            }
            continue;
        };
        // `clickhouse+https://`, and `jdbc:clickhouse:https://`: how it's asked, which is TLS or not.
        let (inner, rest) = match rest.split_once("://") {
            Some((inner @ ("http" | "https"), after)) if driver == Driver::Clickhouse => (inner, after),
            _ => ("", rest),
        };
        let web = match (driver, name, library, inner) {
            (Driver::Clickhouse, "clickhouses", ..)
            | (Driver::Clickhouse, _, "https", _)
            | (Driver::Clickhouse, _, _, "https") => Some(Tls::Require),
            (Driver::Clickhouse, _, "http", _) | (Driver::Clickhouse, _, _, "http") => Some(Tls::Off),
            _ => None,
        };
        let slashes = slashes || !inner.is_empty();
        // A file's may go without the slashes: `sqlite:shop.db`, `jdbc:sqlite:/data/shop.db`.
        if !slashes && !(driver.is_file() && rest.starts_with(|c: char| !c.is_whitespace())) {
            continue;
        }
        if library == "ssh" {
            problem = NotRead::OverSsh;
            break;
        }
        let first = if jdbc { start - "jdbc:".len() } else { start };
        let quote = before[..first].chars().next_back().and_then(closing);
        let rest = ends(rest, quote, driver.is_file());
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        return Ok(match driver {
            Driver::Sqlite | Driver::Duckdb => file(driver, rest),
            Driver::Clickhouse => clickhouse(server(driver, rest), web),
            Driver::Postgres | Driver::Mysql | Driver::Mariadb => server(driver, rest),
        });
    }
    Err(problem)
}

/// `https://host:8443`, or `http` and 8123: ClickHouse's ports, which no web page is likely to
/// have, or one of its Cloud's names. Any other page isn't a database.
fn clickhouse_page(scheme: &str, rest: &str, before: &str, start: usize) -> Option<FromUrl> {
    let web = match scheme {
        "https" => Tls::Require,
        "http" => Tls::Off,
        _ => return None,
    };
    let quote = before[..start].chars().next_back().and_then(closing);
    let rest = ends(rest, quote, false);
    let url = server(Driver::Clickhouse, rest.strip_prefix("//").unwrap_or(rest));
    // Its Cloud's own pages have such names too.
    let page = ["console.", "auth.", "api.", "status."].iter().any(|own| url.host.starts_with(own));
    let its_own =
        matches!(url.port.as_deref(), Some("8123" | "8443")) || is_clickhouse_cloud(&url.host) && !page;
    // A page of the server's own, `/play` or `/dashboard`, isn't the name of a database.
    let of_its_own = matches!(url.database.as_str(), "play" | "dashboard" | "ping" | "binary" | "merges");
    its_own.then(|| {
        let database = if of_its_own { String::new() } else { url.database.clone() };
        clickhouse(FromUrl { database, ..url }, Some(web))
    })
}

/// What's ClickHouse's alone in its URL. `web`: whether it's asked with TLS, where the URL's
/// first words say.
fn clickhouse(mut url: FromUrl, web: Option<Tls>) -> FromUrl {
    // Said twice, the stricter holds.
    url.tls = url.tls.max(web);
    if url.tls.is_none() {
        url.tls = match url.port.as_deref() {
            Some("8443" | "9440") => Some(Tls::Require),
            _ if is_clickhouse_cloud(&url.host) => Some(Tls::Require),
            None | Some("8123" | "9000") => Some(Tls::Off),
            // One of somebody's own says nothing.
            Some(_) => None,
        };
    }
    // Asked the way it's asked here, whatever the port is it's that one.
    let native = web.is_none() && matches!(url.port.as_deref(), Some("9000" | "9440"));
    if native || url.port.is_none() {
        let its = url.tls.map_or(HttpTls::Off, Tls::http).port().to_string();
        url.native_port = url.port.replace(its);
    }
    url
}

/// What ends a URL that `open` comes before.
fn closing(open: char) -> Option<char> {
    Some(match open {
        '"' | '\'' | '`' => open,
        '“' => '”',
        '‘' => '’',
        '<' => '>',
        _ => return None,
    })
}

/// The URL at the start of `text`: up to its closing quote, or else the first
/// white space. A file's path may hold spaces, so without quotes it takes the
/// rest of the line; and so may the words standing for a password, `[YOUR PASSWORD]`.
fn ends(text: &str, quote: Option<char>, file: bool) -> &str {
    if let Some(end) = quote.and_then(|q| text.find(q)) {
        return text[..end].trim_end();
    }
    if file {
        return text.split(" #").next().unwrap_or(text).trim_end().trim_end_matches([';', ',']);
    }
    let mut from = 0;
    let end = loop {
        let Some(at) = text[from..].find(|c: char| c.is_whitespace() || matches!(c, '[' | '<' | '{')) else {
            break text.len();
        };
        let close = match text.as_bytes()[from + at] {
            b'[' => ']',
            b'<' => '>',
            b'{' => '}',
            _ => break from + at,
        };
        from += at + text[from + at..].find(close).unwrap_or(0) + 1;
    };
    text[..end].trim_end_matches([';', ','])
}

fn blank(driver: Driver) -> FromUrl {
    FromUrl {
        driver,
        host: String::new(),
        port: None,
        user: None,
        password: None,
        database: String::new(),
        tls: None,
        timeout: None,
        path: String::new(),
        read_only: false,
        missing_password: None,
        direct: false,
        servers: 1,
        native_port: None,
        unchecked: false,
        left_out: Vec::new(),
    }
}

/// `path?setting=value`. Three slashes start a path at the top, as four do.
fn file(driver: Driver, rest: &str) -> FromUrl {
    let mut url = blank(driver);
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut path = decoded(path);
    if path.starts_with("//") {
        path.remove(0);
    }
    // Windows: `sqlite:///C:/data/shop.db`.
    let mut start = path.chars();
    if start.next() == Some('/')
        && start.next().is_some_and(|c| c.is_ascii_alphabetic())
        && start.next() == Some(':')
    {
        path.remove(0);
    }
    // A database in memory has no file to open.
    if !matches!(path.as_str(), ":memory:" | "/:memory:") {
        url.path = path;
    }
    for (name, value) in settings(query) {
        match (name.as_str(), value.to_ascii_lowercase().as_str()) {
            ("mode", "ro") | ("access_mode", "read_only") => url.read_only = true,
            _ => url.leave_out(name),
        }
    }
    url
}

/// `user:password@host:port/database?setting=value`.
fn server(driver: Driver, rest: &str) -> FromUrl {
    let mut url = blank(driver);
    let (main, query) = apart(rest);
    // The last @, as a password copied as it is may hold others.
    let (who, main) = main.rsplit_once('@').map_or((None, main), |(who, main)| (Some(who), main));
    let (servers, name) = main.split_once('/').unwrap_or((main, ""));
    url.database = decoded(name.trim_end_matches('/'));
    let (user, password) = who.map_or((None, None), |who| match who.split_once(':') {
        Some((user, password)) => (Some(user), Some(password)),
        None => (Some(who), None),
    });
    url.user = user.map(decoded);
    url.password = password.map(decoded);
    url.servers = servers.split(',').count();
    let first = servers.split(',').next().unwrap_or(servers);
    let (host, port) = host_and_port(first);
    url.host = decoded(host);
    url.port = port.map(str::to_owned);

    for (name, value) in settings(query) {
        let value = decoded(value);
        match name.to_ascii_lowercase().as_str() {
            "sslmode" | "ssl-mode" | "ssl_mode" | "ssl" | "usessl" | "sslaccept" | "tls" => {
                match Tls::of(&value) {
                    // Said twice, the stricter holds.
                    Some(tls) => url.tls = url.tls.max(Some(tls)),
                    // JDBC's, for ClickHouse: whether its certificate is checked, not whether there's TLS.
                    None if driver == Driver::Clickhouse && value.eq_ignore_ascii_case("none") => {
                        url.unchecked = true;
                    }
                    None => url.leave_out(name),
                }
            }
            // ClickHouse's, by the names of its own programs and libraries.
            "secure" if driver == Driver::Clickhouse => match Tls::of(&value) {
                Some(tls) => url.tls = url.tls.max(Some(tls)),
                None => url.leave_out(name),
            },
            "skip_verify" | "verify" | "accept-invalid-certificate" if driver == Driver::Clickhouse => {
                let word = value.to_ascii_lowercase();
                url.unchecked |=
                    matches!(word.as_str(), "1" | "true") != (name.eq_ignore_ascii_case("verify"));
            }
            "username" if driver == Driver::Clickhouse && url.user.is_none() => url.user = Some(value),
            "database" | "db" if driver == Driver::Clickhouse && url.database.is_empty() => {
                url.database = value;
            }
            "connect_timeout" => match value.parse().ok().filter(|t| (1..=300).contains(t)) {
                Some(seconds) => url.timeout = Some(seconds),
                None => url.leave_out(name),
            },
            // Where the rest of the URL doesn't say, as JDBC's never does.
            "user" if url.user.is_none() => url.user = Some(value),
            "password" if url.password.is_none() => url.password = Some(value),
            "host" if url.host.is_empty() => url.host = value,
            "port" if url.port.is_none() => url.port = Some(value),
            "dbname" if url.database.is_empty() => url.database = value,
            _ => url.leave_out(name),
        }
    }

    url.user = url.user.filter(|u| !u.is_empty());
    url.password = url.password.filter(|p| !p.is_empty());
    if url.password.as_deref().is_some_and(stands_for_a_password) {
        url.missing_password = url.password.take();
    }
    if url.host.is_empty() {
        url.host = "localhost".to_owned();
    }
    // Neon's pooler can't be worked through yet (reports/Connection poolers.md),
    // and its direct address is the same without the word.
    if let Some((name, domain)) = url.host.split_once('.')
        && let Some(direct) = name.strip_suffix("-pooler")
        && domain.to_ascii_lowercase().ends_with(".neon.tech")
    {
        url.host = format!("{direct}.{domain}");
        url.direct = true;
    }
    url
}

impl FromUrl {
    pub fn driver(&self) -> Driver {
        self.driver
    }

    /// Notes a setting the form has no box for. Only what reads as a setting's
    /// name is kept: anything else could be a piece of a password.
    fn leave_out(&mut self, name: String) {
        let named = !name.is_empty()
            && name.len() <= 40
            && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
        if named && !self.left_out.contains(&name) {
            self.left_out.push(name);
        }
    }
}

/// A URL's address and its settings: the first `?` with a setting's name after
/// it. A password copied as it is may hold a `?`, which the `@` that ends it
/// gives away.
fn apart(rest: &str) -> (&str, &str) {
    for (at, _) in rest.match_indices('?') {
        let (main, query) = (&rest[..at], &rest[at + 1..]);
        let name = query.split(['=', '&']).next().unwrap_or(query);
        let address = main.split('/').next().unwrap_or(main);
        if !name.contains('@') && (main.contains('@') || is_address(address)) {
            return (main, query);
        }
    }
    (rest, "")
}

/// Whether it can only be `host` or `host:port`, or several, and not the start
/// of `user:password`.
fn is_address(text: &str) -> bool {
    text.split(',').all(|one| {
        let (host, port) = host_and_port(one);
        port.is_none_or(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) && !host.contains(':')
            || one.starts_with('[')
    })
}

/// `host:port`, an IPv6 address going in square brackets.
fn host_and_port(text: &str) -> (&str, Option<&str>) {
    if let Some((host, after)) = text.strip_prefix('[').and_then(|t| t.split_once(']'))
        && host.contains(':')
    {
        return (host, after.strip_prefix(':').filter(|p| !p.is_empty()));
    }
    match text.rsplit_once(':') {
        Some((host, port)) => (host, Some(port).filter(|p| !p.is_empty())),
        None => (text, None),
    }
}

/// `a=1&b=2`, the names decoded.
fn settings(query: &str) -> impl Iterator<Item = (String, &str)> {
    query.split('&').filter(|s| !s.is_empty()).map(|setting| {
        let (name, value) = setting.split_once('=').unwrap_or((setting, ""));
        (decoded(name), value)
    })
}

/// `%40` as `@`. A `%` that starts no such code stays, as in a password copied
/// as it is; and so does everything when the codes make no text.
fn decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let digit = |at: usize| bytes.get(at).and_then(|b| char::from(*b).to_digit(16));
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (digit(i + 1), digit(i + 2))
        {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// Whether it's words for a password and not one: `[YOUR-PASSWORD]`,
/// `<password>`, `$DB_PASSWORD`, `your_password`, or the stars a page shows
/// until it's asked to reveal it. "password" alone is one people use.
fn stands_for_a_password(text: &str) -> bool {
    if text.chars().count() >= 3 && text.chars().all(|c| matches!(c, '*' | '•' | '●' | '.' | '…')) {
        return true;
    }
    let says_so = |inner: &str| {
        let inner = inner.to_lowercase();
        ["pass", "pwd", "secret"].iter().any(|word| inner.contains(word))
            && inner.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' ' | '.'))
    };
    let within = [("[", "]"), ("<", ">"), ("${", "}"), ("{{", "}}"), ("{", "}")];
    let inside = |(open, close): &(&str, &str)| text.strip_prefix(open)?.strip_suffix(close);
    let shell = text.strip_prefix('$').filter(|t| t.chars().all(|c| c.is_ascii_uppercase() || c == '_'));
    let yours = Some(text).filter(|t| t.to_lowercase().starts_with("your"));
    within.iter().filter_map(inside).chain(shell).chain(yours).any(says_so)
}

/// Whether `host` is the computer the app runs on.
pub fn is_this_computer(host: &str) -> bool {
    let host = host.trim().trim_matches(['[', ']']).to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.starts_with("127.")
        || matches!(host.as_str(), "::1" | "0.0.0.0")
        // A socket file.
        || host.starts_with('/')
}

impl Draft {
    /// Puts what a URL says in the boxes it speaks of. The name, SSH and the
    /// environment stay as they are, and so do the settings it doesn't mention.
    /// A saved password it doesn't give is kept for the same user on the same
    /// server; anywhere else the box is emptied, so it's never sent there.
    pub fn fill(&mut self, url: &FromUrl, password_saved: bool) {
        // MariaDB's servers go by mysql:// too: picked already, it stays.
        self.driver = match (self.driver, url.driver) {
            (Driver::Mariadb, Driver::Mysql) => Driver::Mariadb,
            (_, driver) => driver,
        };
        if self.driver.is_file() {
            self.path = url.path.clone();
            if url.read_only {
                match self.driver {
                    Driver::Duckdb => self.allow_changes = false,
                    Driver::Sqlite
                    | Driver::Postgres
                    | Driver::Mysql
                    | Driver::Mariadb
                    | Driver::Clickhouse => {
                        self.read_only = true;
                    }
                }
            }
            return;
        }
        let user = url.user.clone().unwrap_or_else(|| self.user.clone());
        let same = self.host.trim().eq_ignore_ascii_case(&url.host) && self.user.trim() == user;
        match &url.password {
            Some(password) => self.password = Some(password.clone()),
            None if same => {}
            None => self.password = password_saved.then(String::new),
        }
        self.host = url.host.clone();
        let port = url.port.clone().or_else(|| self.driver.default_port().map(|p| p.to_string()));
        self.port = port.unwrap_or_default();
        self.user = user;
        self.database = url.database.clone();
        if let Some(tls) = url.tls {
            match self.driver {
                Driver::Postgres => self.pg_ssl = tls.postgres(),
                Driver::Clickhouse => self.http_tls = tls.http(),
                Driver::Mysql | Driver::Mariadb | Driver::Sqlite | Driver::Duckdb => {
                    self.my_tls = tls.mysql();
                }
            }
        }
        if let Some(seconds) = url.timeout {
            self.timeout = seconds.to_string();
        }
    }

    /// Puts the boxes [`Draft::fill`] writes back as `before` has them.
    pub fn unfill(&mut self, before: &Draft) {
        let before = before.clone();
        self.driver = before.driver;
        self.host = before.host;
        self.port = before.port;
        self.user = before.user;
        self.password = before.password;
        self.database = before.database;
        self.pg_ssl = before.pg_ssl;
        self.my_tls = before.my_tls;
        self.http_tls = before.http_tls;
        self.timeout = before.timeout;
        self.path = before.path;
        self.read_only = before.read_only;
        self.allow_changes = before.allow_changes;
    }

    /// The environment a new connection to where it points starts with: Local
    /// for a file and for this computer. Anything else isn't guessed: only
    /// Staging and Prod ask before a write, so a production database taken for
    /// another would go unguarded (decided 2026-12-27).
    pub fn likely_environment(&self) -> Option<Environment> {
        let here = self.driver.is_file() || (is_this_computer(&self.host) && !self.ssh_enabled);
        here.then_some(Environment::Local)
    }
}

#[cfg(test)]
mod tests;
