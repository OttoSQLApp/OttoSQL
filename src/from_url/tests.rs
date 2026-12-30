use super::*;

/// The form a new connection starts with, filled in from `text`.
fn filled(text: &str) -> Draft {
    let mut draft = Draft::new();
    draft.fill(&good(text), false);
    draft
}

fn good(text: &str) -> FromUrl {
    read(text).unwrap_or_else(|e| panic!("{text}: {e:?}"))
}

fn bad(text: &str) -> NotRead {
    read(text).err().unwrap_or_else(|| panic!("{text} was read"))
}

/// Host, port, user, password and database, as the form has them.
fn boxes(text: &str) -> [String; 5] {
    let d = filled(text);
    [d.host, d.port, d.user, d.password.unwrap_or_default(), d.database]
}

#[test]
fn the_urls_that_services_give_out() {
    let neon = "postgresql://alex:kP4wXq7LmZ@ep-cool-darkness-a5b2-pooler.us-east-2.aws.neon.tech/neondb?sslmode=require&channel_binding=require";
    let d = filled(neon);
    assert_eq!(d.driver, Driver::Postgres);
    assert_eq!(
        boxes(neon),
        ["ep-cool-darkness-a5b2.us-east-2.aws.neon.tech", "5432", "alex", "kP4wXq7LmZ", "neondb"]
    );
    assert_eq!(d.pg_ssl, PgSsl::Require);
    let url = good(neon);
    assert!(url.direct);
    assert_eq!(url.left_out, ["channel_binding"]);

    let supabase = "postgresql://postgres:[YOUR-PASSWORD]@db.abcdefghijklmnop.supabase.co:5432/postgres";
    assert_eq!(boxes(supabase), ["db.abcdefghijklmnop.supabase.co", "5432", "postgres", "", "postgres"]);
    assert_eq!(good(supabase).missing_password.as_deref(), Some("[YOUR-PASSWORD]"));

    // Its pooler's user has the project's name in it, and its address is left as it is.
    let pooler = "postgresql://postgres.abcdefgh:s3cret@aws-0-eu-west-1.pooler.supabase.com:6543/postgres";
    assert_eq!(
        boxes(pooler),
        ["aws-0-eu-west-1.pooler.supabase.com", "6543", "postgres.abcdefgh", "s3cret", "postgres"]
    );
    assert!(!good(pooler).direct);

    let railway = "mysql://root:hG7tRw2Qx@viaduct.proxy.rlwy.net:33811/railway";
    assert_eq!(filled(railway).driver, Driver::Mysql);
    assert_eq!(boxes(railway), ["viaduct.proxy.rlwy.net", "33811", "root", "hG7tRw2Qx", "railway"]);

    // DigitalOcean's, for MySQL.
    let aiven = "mysql://doadmin:AVNS_x@db-1.ondigitalocean.com:25060/defaultdb?ssl-mode=REQUIRED";
    assert_eq!(filled(aiven).my_tls, MyTls::Required);
    assert!(good(aiven).left_out.is_empty());
}

#[test]
fn every_scheme_people_write() {
    for (scheme, driver) in [
        ("postgres", Driver::Postgres),
        ("postgresql", Driver::Postgres),
        ("PostgreSQL", Driver::Postgres),
        ("pgsql", Driver::Postgres),
        ("postgis", Driver::Postgres),
        ("postgresql+psycopg2", Driver::Postgres),
        ("postgresql+asyncpg", Driver::Postgres),
        ("jdbc:postgresql", Driver::Postgres),
        ("mysql", Driver::Mysql),
        ("mysql2", Driver::Mysql),
        ("mysql+pymysql", Driver::Mysql),
        ("jdbc:mysql", Driver::Mysql),
        ("mariadb", Driver::Mariadb),
        ("mariadb+mariadbconnector", Driver::Mariadb),
        ("jdbc:mariadb", Driver::Mariadb),
    ] {
        let d = filled(&format!("{scheme}://ann:pw@db.example.com/shop"));
        assert_eq!(d.driver, driver, "{scheme}");
        assert_eq!((d.host.as_str(), d.database.as_str()), ("db.example.com", "shop"), "{scheme}");
        assert_eq!(d.port, driver.default_port().unwrap().to_string(), "{scheme}: the usual port");
    }
}

/// Each as its own docs or library writes it. What's to be known is which port, and TLS or not.
#[test]
fn clickhouse_s_urls() {
    let (off, on) = (HttpTls::Off, HttpTls::On);
    for (url, tls, want) in [
        // Its Cloud's, which gives the address alone.
        (
            "https://ab12cd34ef.eu-west-1.aws.clickhouse.cloud:8443",
            on,
            ["ab12cd34ef.eu-west-1.aws.clickhouse.cloud", "8443", "", "", ""],
        ),
        (
            "https://ab12cd34ef.eu-west-1.aws.clickhouse.cloud",
            on,
            ["ab12cd34ef.eu-west-1.aws.clickhouse.cloud", "8443", "", "", ""],
        ),
        (
            "clickhouse://default:pw@ab12cd34ef.eu-west-1.aws.clickhouse.cloud/default",
            on,
            ["ab12cd34ef.eu-west-1.aws.clickhouse.cloud", "8443", "default", "pw", "default"],
        ),
        ("https://ann:p%40w@db.example.com:8443/shop", on, ["db.example.com", "8443", "ann", "p@w", "shop"]),
        ("http://ann:pw@localhost:8123/shop?user=bob", off, ["localhost", "8123", "ann", "pw", "shop"]),
        ("http://localhost:8123/play", off, ["localhost", "8123", "", "", ""]),
        (
            "http://localhost:8123/?user=ann&password=pw&database=shop",
            off,
            ["localhost", "8123", "ann", "pw", "shop"],
        ),
        ("clickhouse://localhost", off, ["localhost", "8123", "", "", ""]),
        ("clickhouse://ann:pw@h:8123/shop", off, ["h", "8123", "ann", "pw", "shop"]),
        ("clickhouse://ann:pw@h:8443/shop", on, ["h", "8443", "ann", "pw", "shop"]),
        // The ports of its other protocol are put right.
        ("clickhouse://ann:pw@h:9000/shop", off, ["h", "8123", "ann", "pw", "shop"]),
        ("clickhouse://ann:pw@h:9440/shop", on, ["h", "8443", "ann", "pw", "shop"]),
        ("clickhouse://ann:pw@h:9000/shop?secure=true", on, ["h", "8443", "ann", "pw", "shop"]),
        ("clickhouse://h?username=ann&password=pw&db=shop&secure=1", on, ["h", "8443", "ann", "pw", "shop"]),
        ("clickhouse+native://ann:pw@h/shop", off, ["h", "8123", "ann", "pw", "shop"]),
        ("clickhouse+http://ann:pw@h:9000/shop", off, ["h", "9000", "ann", "pw", "shop"]),
        ("clickhouse+https://ann:pw@h/shop", on, ["h", "8443", "ann", "pw", "shop"]),
        ("clickhousedb://ann:pw@h/shop?secure=true", on, ["h", "8443", "ann", "pw", "shop"]),
        ("jdbc:clickhouse://h:8123/shop?user=ann&password=pw", off, ["h", "8123", "ann", "pw", "shop"]),
        ("jdbc:clickhouse:http://h:8123/shop", off, ["h", "8123", "", "", "shop"]),
        ("jdbc:ch:https://h/shop?user=ann", on, ["h", "8443", "ann", "", "shop"]),
        ("jdbc:ch://h/shop?ssl=true&sslmode=strict", on, ["h", "8443", "", "", "shop"]),
        ("url = \"jdbc:ch:https://ann:pw@h:18443/shop\"", on, ["h", "18443", "ann", "pw", "shop"]),
        ("CLICKHOUSE_URL='https://ann:pw@h:8443/shop' # there", on, ["h", "8443", "ann", "pw", "shop"]),
        (
            "curl 'https://ab.eu.aws.clickhouse.cloud:8443' --data 'x'",
            on,
            ["ab.eu.aws.clickhouse.cloud", "8443", "", "", ""],
        ),
    ] {
        let d = filled(url);
        assert_eq!((d.driver, d.http_tls), (Driver::Clickhouse, tls), "{url}");
        assert_eq!(boxes(url), want, "{url}");
        assert!(good(url).left_out.iter().all(|name| name == "user"), "{url}: {:?}", good(url).left_out);
    }
    // One of somebody's own port says nothing of TLS, so the box stays as it is.
    let mut d = Draft::new();
    d.http_tls = HttpTls::On;
    d.fill(&good("clickhouse://h:18123"), false);
    assert_eq!((d.http_tls, d.port.as_str()), (HttpTls::On, "18123"));

    assert_eq!(good("clickhouse://h:9000").native_port.as_deref(), Some("9000"));
    assert_eq!(good("clickhouse://h:9440").native_port.as_deref(), Some("9440"));
    for url in ["clickhouse://h", "clickhouse://h:8123", "clickhouse+http://h:9000"] {
        assert_eq!(good(url).native_port, None, "{url}");
    }
    // A certificate is left unchecked by whoever connects, never by a URL.
    for (setting, unchecked) in [
        ("skip_verify=true", true),
        ("skip_verify=1", true),
        ("skip_verify=false", false),
        ("verify=false", true),
        ("verify=true", false),
        ("sslmode=none", true),
        ("sslmode=strict", false),
    ] {
        let url = format!("clickhouse://h?secure=true&{setting}");
        assert_eq!((good(&url).unchecked, filled(&url).http_tls), (unchecked, on), "{url}");
        assert!(good(&url).left_out.is_empty(), "{url}: {:?}", good(&url).left_out);
    }
    assert_eq!(good("clickhouse://h?dial_timeout=10s&secure=maybe").left_out, ["dial_timeout", "secure"]);
}

/// A web page isn't a database, whatever's in its address.
#[test]
fn a_web_page_isn_t_a_clickhouse_server() {
    for text in [
        "https://example.com",
        "https://example.com:443/clickhouse",
        "http://localhost:8080/shop",
        "https://clickhouse.com/docs",
        "https://console.clickhouse.cloud/services/ab12",
        "https://clickhouse.cloud.example.com/",
        "see https://github.com/ClickHouse/clickhouse-rs/issues/504",
        "http: 8123",
        "https",
    ] {
        assert_eq!(read(text).err(), Some(NotRead::NotAUrl), "{text}");
    }
    // Beside another database's, that's the one.
    let both = "SITE=https://example.com\nDATABASE_URL=postgres://ann:pw@h/shop";
    assert_eq!(filled(both).driver, Driver::Postgres);
}

/// The URL inside what's copied with it.
#[test]
fn what_a_url_is_copied_in() {
    let want = ["db.example.com", "5433", "ann", "pw", "shop"];
    for text in [
        "  postgres://ann:pw@db.example.com:5433/shop\n",
        "DATABASE_URL=postgres://ann:pw@db.example.com:5433/shop",
        "DATABASE_URL=\"postgres://ann:pw@db.example.com:5433/shop\"",
        "export DATABASE_URL='postgres://ann:pw@db.example.com:5433/shop' # production",
        "DATABASE_URL=postgres://ann:pw@db.example.com:5433/shop # production",
        "psql 'postgres://ann:pw@db.example.com:5433/shop'",
        "psql \"postgres://ann:pw@db.example.com:5433/shop?sslmode=require\" -c 'select 1'",
        "$ psql postgres://ann:pw@db.example.com:5433/shop",
        "  url: postgres://ann:pw@db.example.com:5433/shop",
        "\"databaseUrl\": \"postgres://ann:pw@db.example.com:5433/shop\",",
        "spring.datasource.url=jdbc:postgresql://ann:pw@db.example.com:5433/shop",
        "url = \"jdbc:postgresql://ann:pw@db.example.com:5433/shop\"",
        "<postgres://ann:pw@db.example.com:5433/shop>",
        "“postgres://ann:pw@db.example.com:5433/shop”",
        "`postgres://ann:pw@db.example.com:5433/shop`",
        "\u{feff}postgres://ann:pw@db.\u{200b}example.com:5433/shop",
        "postgres://ann:pw@db.example.com:5433/shop;",
        "postgres://ann:pw@db.example.com:5433/shop/",
        "REDIS_URL=redis://cache:6379\nDATABASE_URL=postgres://ann:pw@db.example.com:5433/shop\n",
        "# DATABASE_URL=postgres://old:old@localhost/old\nDATABASE_URL=postgres://ann:pw@db.example.com:5433/shop",
        "# DATABASE_URL=postgres://ann:pw@db.example.com:5433/shop",
    ] {
        assert_eq!(boxes(text), want, "{text}");
    }
}

/// Coded, as they should be, and copied as they are, as they often are.
#[test]
fn passwords_with_anything_in_them() {
    for (written, password) in [
        ("p%40ss%3Aw%2Frd%3F%23", "p@ss:w/rd?#"),
        ("p@ss", "p@ss"),
        ("p:ss:w", "p:ss:w"),
        ("a/b+c==", "a/b+c=="),
        ("what?now", "what?now"),
        ("a?b=c", "a?b=c"),
        ("n#1", "n#1"),
        ("100%", "100%"),
        ("50%25", "50%"),
        ("%zz", "%zz"),
        ("p@a/b", "p@a/b"),
        ("%C3%A9t%C3%A9", "été"),
        ("été", "été"),
        // Codes that make no text are taken as they're written.
        ("%ff%fe", "%ff%fe"),
        ("[abc", "[abc"),
        ("a<b", "a<b"),
        ("$1x&y", "$1x&y"),
        ("password", "password"),
        ("[hunter2]", "[hunter2]"),
        ("$ecretpass", "$ecretpass"),
    ] {
        for (tail, database) in [("", ""), ("/shop", "shop"), ("/shop?sslmode=require", "shop")] {
            let url = format!("postgres://ann:{written}@db.example.com:5433{tail}");
            assert_eq!(boxes(&url), ["db.example.com", "5433", "ann", password, database], "{url}");
            assert_eq!(good(&url).missing_password, None, "{url}");
        }
    }
    // An @ among the settings isn't the address's.
    let url = "postgresql://db.example.com/shop?user=ann@corp.example&password=a@b";
    assert_eq!(boxes(url), ["db.example.com", "5432", "ann@corp.example", "a@b", "shop"]);
}

#[test]
fn words_that_stand_for_a_password() {
    for words in [
        "[YOUR-PASSWORD]",
        "[YOUR PASSWORD]",
        "%5BYOUR-PASSWORD%5D",
        "<password>",
        "<db_password>",
        "${DB_PASSWORD}",
        "{password}",
        "{{ password }}",
        "$DB_PASSWORD",
        "YOUR_PASSWORD",
        "yourpassword",
        "****",
        "••••••••",
        "...",
    ] {
        let text = format!("postgres://ann:{words}@db.example.com/shop");
        let url = good(&text);
        assert_eq!(url.missing_password.as_deref(), Some(decoded(words).as_str()), "{text}");
        assert_eq!(boxes(&text), ["db.example.com", "5432", "ann", "", "shop"], "{text}");
    }
}

#[test]
fn hosts_ports_and_what_s_missing() {
    for (url, want) in [
        ("postgres://localhost", ["localhost", "5432", "", "", ""]),
        ("postgres://", ["localhost", "5432", "", "", ""]),
        ("postgres:///shop", ["localhost", "5432", "", "", "shop"]),
        ("postgres://ann@localhost/shop", ["localhost", "5432", "ann", "", "shop"]),
        ("postgres://ann:@localhost/shop", ["localhost", "5432", "ann", "", "shop"]),
        ("postgres://:pw@localhost/shop", ["localhost", "5432", "", "pw", "shop"]),
        ("postgres://ann:pw@[::1]:5433/shop", ["::1", "5433", "ann", "pw", "shop"]),
        ("postgres://ann:pw@[2001:db8::7]/shop", ["2001:db8::7", "5432", "ann", "pw", "shop"]),
        ("postgres://ann:pw@h/my%20shop", ["h", "5432", "ann", "pw", "my shop"]),
        ("postgres://ann:pw@h:/shop", ["h", "5432", "ann", "pw", "shop"]),
        // A port that's no number is shown as it is: the form says what's wrong with it.
        ("postgres://ann:pw@h:PORT/shop", ["h", "PORT", "ann", "pw", "shop"]),
        ("postgres://%2Fcloudsql%2Fproj%3Aeu%3Adb/shop", ["/cloudsql/proj:eu:db", "5432", "", "", "shop"]),
        (
            "postgres:///shop?host=/var/run/postgresql&user=ann",
            ["/var/run/postgresql", "5432", "ann", "", "shop"],
        ),
        ("postgres://?host=h&port=5433&dbname=shop&user=ann&password=pw", ["h", "5433", "ann", "pw", "shop"]),
        ("jdbc:mysql://h:3307/shop?user=ann&password=p%26w", ["h", "3307", "ann", "p&w", "shop"]),
    ] {
        assert_eq!(boxes(url), want, "{url}");
    }
    let several = "postgres://ann:pw@one.example:5433,two.example:5434/shop";
    assert_eq!(boxes(several), ["one.example", "5433", "ann", "pw", "shop"]);
    assert_eq!(good(several).servers, 2);
}

#[test]
fn settings_and_the_boxes_they_have() {
    let pg = |query: &str| filled(&format!("postgres://ann:pw@h/shop?{query}"));
    for (query, ssl) in [
        ("", PgSsl::Prefer),
        ("sslmode=disable", PgSsl::Disable),
        ("sslmode=allow", PgSsl::Prefer),
        ("sslmode=require", PgSsl::Require),
        ("sslmode=verify-ca", PgSsl::VerifyCa),
        ("sslmode=verify-full", PgSsl::VerifyFull),
        ("ssl=true", PgSsl::Require),
        // The stricter of two, in either order.
        ("ssl=true&sslmode=verify-full", PgSsl::VerifyFull),
        ("sslmode=verify-full&ssl=true", PgSsl::VerifyFull),
    ] {
        assert_eq!(pg(query).pg_ssl, ssl, "{query}");
    }
    for (query, tls) in [
        ("ssl-mode=DISABLED", MyTls::Disabled),
        ("ssl-mode=PREFERRED", MyTls::Preferred),
        ("sslMode=VERIFY_CA", MyTls::VerifyCa),
        ("ssl_mode=verify_identity", MyTls::VerifyIdentity),
        ("useSSL=true", MyTls::Required),
        ("sslaccept=strict", MyTls::VerifyIdentity),
    ] {
        assert_eq!(filled(&format!("mysql://ann:pw@h/shop?{query}")).my_tls, tls, "{query}");
    }
    assert_eq!(pg("connect_timeout=30").timeout, "30");
    for no in ["0", "301", "15s", ""] {
        assert_eq!(pg(&format!("connect_timeout={no}")).timeout, "10", "{no}");
        assert_eq!(good(&format!("postgres://h/shop?connect_timeout={no}")).left_out, ["connect_timeout"]);
    }
    let url =
        good("postgres://h/shop?schema=public&pgbouncer=true&schema=other&sslmode=odd&=x&&application_name");
    assert_eq!(url.left_out, ["schema", "pgbouncer", "sslmode", "application_name"]);
}

/// What isn't a setting's name isn't said: it may be a piece of a password.
#[test]
fn nothing_odd_is_named_as_left_out() {
    let long = "x".repeat(41);
    let url = good(&format!("postgres://ann:pw@h/shop?p%40ss=1&{long}=1&a%20b"));
    assert!(url.left_out.is_empty(), "{:?}", url.left_out);
}

#[test]
fn files() {
    for (url, path) in [
        ("sqlite:///Users/sam/data/shop.db", "/Users/sam/data/shop.db"),
        ("sqlite:////Users/sam/data/shop.db", "/Users/sam/data/shop.db"),
        ("sqlite3:///Users/sam/data/shop.db", "/Users/sam/data/shop.db"),
        ("sqlite:/Users/sam/data/shop.db", "/Users/sam/data/shop.db"),
        ("jdbc:sqlite:/Users/sam/data/shop.db", "/Users/sam/data/shop.db"),
        ("DATABASE_URL=\"sqlite:///Users/sam/data/shop.db\"", "/Users/sam/data/shop.db"),
        ("sqlite:///Users/sam/My Data/shop.db # local", "/Users/sam/My Data/shop.db"),
        ("sqlite:///Users/sam/My%20Data/shop.db?mode=rwc", "/Users/sam/My Data/shop.db"),
        ("sqlite:///C:/data/shop.db", "C:/data/shop.db"),
        ("sqlite://~/data/shop.db", "~/data/shop.db"),
        ("sqlite://shop.db", "shop.db"),
        ("sqlite:shop.db", "shop.db"),
        ("sqlite::memory:", ""),
        ("sqlite:///:memory:", ""),
        ("sqlite://", ""),
    ] {
        let d = filled(url);
        assert_eq!((d.driver, d.path.as_str()), (Driver::Sqlite, path), "{url}");
        assert!(!d.read_only, "{url}");
        // The server's boxes are left alone.
        assert_eq!((d.host.as_str(), d.port.as_str(), d.password), ("localhost", "5432", None), "{url}");
    }
    let duck = filled("duckdb:///Users/sam/data/events.duckdb");
    assert_eq!((duck.driver, duck.path.as_str()), (Driver::Duckdb, "/Users/sam/data/events.duckdb"));
    assert!(!duck.allow_changes);
    assert!(filled("sqlite:///data/shop.db?mode=ro").read_only);
    assert_eq!(good("sqlite:///data/shop.db?mode=rwc").left_out, ["mode"]);
}

#[test]
fn what_isn_t_read_says_why() {
    for text in [
        "",
        "   \n ",
        "select * from customers",
        "db.example.com",
        "db.example.com:5432",
        "https://neon.tech/docs/postgres",
        "https://ann:pw@example.com/postgres?x=postgresql",
        "postgres:pw@localhost",
        "sqlite: a small database",
        "prisma+postgres://accelerate.prisma-data.net/?api_key=x",
        "::::",
        "://",
        "é://ü",
    ] {
        assert_eq!(bad(text), NotRead::NotAUrl, "{text}");
    }
    for (text, name) in [
        ("mongodb://sam:pw@h/app", "MongoDB"),
        ("mongodb+srv://sam:pw@cluster0.example.net/app", "MongoDB"),
        ("REDIS_URL=redis://cache:6379\nMONGO_URL=mongodb://h/app", "Redis"),
        ("jdbc:sqlserver://h:1433;databaseName=app", "SQL Server"),
        ("jdbc:oracle:thin:@h:1521/app", "Oracle"),
    ] {
        assert_eq!(bad(text), NotRead::Other(name), "{text}");
        assert_eq!(bad(text).says().0, format!("OttoSQL doesn't open {name} databases"));
    }
    // TablePlus's, for a database reached over SSH: its last part would read as another server.
    let over_ssh = "postgresql+ssh://deploy@bastion.example/ann:pw@10.0.0.5/shop";
    assert_eq!(bad(over_ssh), NotRead::OverSsh);
}

/// No message, whatever's pasted, repeats any of it.
#[test]
fn no_reason_repeats_what_was_pasted() {
    for text in ["mongodb://sam:hunter2@h/app", "postgresql+ssh://a@b/c:hunter2@h/d", "hunter2"] {
        let (title, hint) = bad(text).says();
        assert!(!title.contains("hunter2") && !hint.contains("hunter2"));
    }
}

/// Never a panic, wherever the text is cut short or whatever's in it.
#[test]
fn any_text_at_all_can_be_pasted() {
    let whole = "export X=\"jdbc:postgresql+x://ünï:p%4@[::1]:5433,h2:1/db%zz?ssl=1&a=%&b#c\" 'sqlite:///é b?mode=ro'";
    for (i, _) in whole.char_indices() {
        let _ = read(&whole[..i]);
        let _ = read(&whole[i..]);
        for odd in ["%", "@", ":", "/", "?", "[", "]", "<", "\"", "é", "\u{a0}", "😀"] {
            let _ = read(&format!("{}{odd}{}", &whole[..i], &whole[i..]));
        }
    }
}

/// A saved connection's own settings stay, and its password goes nowhere new.
#[test]
fn filling_in_a_saved_connection() {
    let mut saved = Draft::new();
    saved.name = "Shop".into();
    saved.environment = Some(Environment::Prod);
    (saved.host, saved.user, saved.database) = ("db.example.com".into(), "ann".into(), "shop".into());
    saved.pg_ssl = PgSsl::VerifyFull;
    saved.timeout = "30".into();
    saved.ssh_enabled = true;
    saved.ssh_host = "bastion.example".into();
    let fill = |url: &str| {
        let mut d = saved.clone();
        d.fill(&good(url), true);
        d
    };

    let d = fill("postgres://ann:new@db.example.com/other");
    assert_eq!((d.password.as_deref(), d.database.as_str()), (Some("new"), "other"));
    assert_eq!((d.name.as_str(), d.environment, d.id), ("Shop", Some(Environment::Prod), saved.id));
    assert_eq!((d.ssh_enabled, d.ssh_host.as_str()), (true, "bastion.example"));
    // Not made weaker by a URL that doesn't say.
    assert_eq!((d.pg_ssl, d.timeout.as_str()), (PgSsl::VerifyFull, "30"));

    // The saved password: kept for the same user there, given to no one else.
    assert_eq!(fill("postgres://ann@db.example.com/other").password, None);
    assert_eq!(fill("postgres://ann@DB.example.com:5432/other").password, None);
    assert_eq!(fill("postgres://db.example.com/other").password, None);
    assert_eq!(fill("postgres://ann@elsewhere.example/shop").password.as_deref(), Some(""));
    assert_eq!(fill("postgres://bob@db.example.com/shop").password.as_deref(), Some(""));

    // Undo puts back all it wrote, and nothing else.
    let mut d = fill("mysql://bob:pw@elsewhere.example:3307/app?ssl-mode=REQUIRED&connect_timeout=5");
    assert_eq!((d.driver, d.port.as_str()), (Driver::Mysql, "3307"));
    d.name = "Renamed since".into();
    d.unfill(&saved);
    assert_eq!(d, Draft { name: "Renamed since".into(), ..saved.clone() });
    let mut d = fill("sqlite:///data/shop.db?mode=ro");
    d.unfill(&saved);
    assert_eq!(d, saved);
}

/// MariaDB's servers are given out as mysql:// too.
#[test]
fn mariadb_picked_first_stays() {
    let mut d = Draft::new();
    d.set_driver(Driver::Mariadb);
    d.fill(&good("mysql://ann:pw@h/shop"), false);
    assert_eq!(d.driver, Driver::Mariadb);
    d.fill(&good("postgres://ann:pw@h/shop"), false);
    assert_eq!((d.driver, d.port.as_str()), (Driver::Postgres, "5432"));
}

#[test]
fn only_this_computer_is_taken_for_local() {
    for url in [
        "postgres://ann:pw@localhost/shop",
        "postgres://ann:pw@LOCALHOST/shop",
        "postgres://ann:pw@127.0.0.1:5433/shop",
        "postgres://ann:pw@[::1]/shop",
        "postgres:///shop",
        "postgres:///shop?host=/var/run/postgresql",
        "mysql://root@app.localhost/shop",
        "sqlite:///data/shop.db",
        "duckdb:///data/shop.duckdb",
    ] {
        assert_eq!(filled(url).likely_environment(), Some(Environment::Local), "{url}");
    }
    for url in [
        "postgres://ann:pw@db.example.com/shop",
        "postgres://ann:pw@10.0.0.5/shop",
        "postgres://ann:pw@localhost.example.com/shop",
        "postgres://ann:pw@notlocalhost/shop",
        "postgres://ann:pw@db/shop",
    ] {
        assert_eq!(filled(url).likely_environment(), None, "{url}");
    }
    // Over SSH, localhost is the SSH server's.
    let mut d = filled("postgres://ann:pw@localhost/shop");
    d.ssh_enabled = true;
    assert_eq!(d.likely_environment(), None);
}

/// Neon's own pooler only, wherever else the word comes.
#[test]
fn only_neon_s_pooler_is_taken_out() {
    let host = |url: &str| filled(url).host;
    assert_eq!(
        host("postgres://a:b@ep-x-1-pooler.c-2.eu-central-1.aws.neon.tech/db"),
        "ep-x-1.c-2.eu-central-1.aws.neon.tech"
    );
    for kept in
        ["ep-x-1.eu-central-1.aws.neon.tech", "db-pooler.example.com", "ep-pooler.notneon.tech", "x-pooler"]
    {
        let url = good(&format!("postgres://a:b@{kept}/db"));
        assert_eq!((url.host.as_str(), url.direct), (kept, false));
    }
}

/// An unpicked environment stops the form, after what's missing in the boxes.
#[test]
fn an_environment_has_to_be_picked() {
    let mut d = filled("postgres://ann:pw@db.example.com/shop");
    d.environment = d.likely_environment();
    let invalid = d.to_config(false).unwrap_err();
    assert_eq!(
        (invalid.field, invalid.message.as_str()),
        (crate::model::Field::Environment, "Pick an environment")
    );
    assert_eq!(invalid.hint.as_deref(), Some("Staging and Prod ask before anything is changed."));
    d.user.clear();
    assert_eq!(d.to_config(false).unwrap_err().field, crate::model::Field::User);
    d.user = "ann".into();
    d.environment = Some(Environment::Prod);
    assert_eq!(d.to_config(false).unwrap().environment, Environment::Prod);
}
