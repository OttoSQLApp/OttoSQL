//! DuckDB's own safety: the file is never harmed, nothing gets out of the engine,
//! and what's read is all there is and exactly what DuckDB says.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use duckdb::Connection;

use super::engine::{self, Conn, Held};
use super::read::{Trouble, stream, working};
use crate::db::stop::Stop;

mod altering;
mod asking;
mod bringing;
mod changing;
mod out;
mod telling;
mod words;

/// Longer than any test would wait.
const ENDLESS: &str =
    "SELECT count(*) FROM range(1000000000) a, range(100000) b WHERE a.range % 7 = b.range % 5";
/// Far sooner than that would end, with room for a busy machine: what takes a second here took
/// six on the public CI's Intel Mac.
const PROMPTLY: Duration = Duration::from_secs(20);

struct Place(tempfile::TempDir);

impl Place {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn at(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    /// Makes a file as another program would, and lets it go.
    fn make(&self, name: &str, sql: &str) -> PathBuf {
        engine::register_pieces().unwrap();
        let path = self.at(name);
        Connection::open(&path).unwrap().execute_batch(sql).unwrap();
        path
    }

    /// What's in the folder, to see that nothing's left there.
    fn files(&self) -> Vec<String> {
        let names = std::fs::read_dir(self.0.path()).unwrap();
        let mut names: Vec<_> = names.map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }
}

fn reading(path: &Path) -> Conn {
    engine::open(path, false).unwrap().connect().unwrap()
}

fn one(conn: &Conn, sql: &str) -> Result<String, String> {
    let outcome = conn.run(sql, None).map_err(|e| e.message())?;
    Ok(outcome.rows[0][0].as_deref().unwrap_or("NULL").to_owned())
}

/// Runs this test program again as another program, which `what` it does to `path`.
/// What it says, once it's done or has said so.
fn another_program(what: &str, path: &Path) -> std::process::Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "db::duckdb_driver::tests::the_other_program", "--nocapture"])
        .env("OTTOSQL_OTHER_PROGRAM", what)
        .env("OTTOSQL_OTHER_PATH", path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

/// Waits for the line the other program says it with.
fn heard(child: &mut std::process::Child) -> String {
    use std::io::BufRead as _;
    let mut lines = std::io::BufReader::new(child.stdout.as_mut().unwrap()).lines();
    lines.find_map(|l| l.unwrap().split_once("OTHER: ").map(|(_, said)| said.to_owned())).unwrap()
}

/// What another program finds when it does `what`.
fn others_say(what: &str, path: &Path) -> String {
    let mut child = another_program(what, path);
    let said = heard(&mut child);
    child.wait().unwrap();
    said
}

/// Whether another program could change the file now.
fn others_can_change(path: &Path) -> bool {
    match others_say("try to change", path).as_str() {
        "opened" => true,
        "locked" => false,
        said => panic!("{said}"),
    }
}

/// Not a test but the other program, when [`another_program`] runs it.
#[test]
fn the_other_program() {
    let Ok(what) = std::env::var("OTTOSQL_OTHER_PROGRAM") else { return };
    let path = PathBuf::from(std::env::var_os("OTTOSQL_OTHER_PATH").unwrap());
    let wait = || drop(std::io::stdin().read_line(&mut String::new()));
    match what.as_str() {
        "try to change" => match Connection::open(&path) {
            Ok(_) => println!("OTHER: opened"),
            // Windows says it the second way.
            Err(e)
                if ["Could not set lock", "being used by another"]
                    .iter()
                    .any(|w| e.to_string().contains(w)) =>
            {
                println!("OTHER: locked")
            }
            Err(e) => println!("OTHER: {e}"),
        },
        "change a SQLite file" => {
            use sqlx::{Connection as _, Executor as _};
            let options = sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .busy_timeout(std::time::Duration::ZERO);
            let began = tokio::runtime::Runtime::new().unwrap().block_on(async {
                let mut other = sqlx::SqliteConnection::connect_with(&options).await?;
                other.execute("BEGIN IMMEDIATE").await.map(drop)
            });
            match began {
                Ok(()) => println!("OTHER: opened"),
                Err(e) if e.to_string().contains("locked") => println!("OTHER: locked"),
                Err(e) => println!("OTHER: {e}"),
            }
        }
        "hold to change" => {
            let _held = Connection::open(&path).unwrap();
            println!("OTHER: has it");
            wait();
        }
        "hold to read" => {
            let config = duckdb::Config::default().access_mode(duckdb::AccessMode::ReadOnly).unwrap();
            let _held = Connection::open_with_flags(&path, config).unwrap();
            println!("OTHER: has it");
            wait();
        }
        // Rows committed but still beside the file, as a crash leaves them.
        "crash" => {
            let held = Connection::open(&path).unwrap();
            held.execute_batch(
                "SET wal_autocheckpoint = '1TB'; INSERT INTO t SELECT * FROM range(1000, 1500)",
            )
            .unwrap();
            println!("OTHER: crashed");
            std::process::abort();
        }
        // As the app commits, and with another change that it hasn't.
        "commit and crash" => {
            let conn = engine::open(&path, true).unwrap().connect().unwrap();
            let edits = [
                "UPDATE plans SET seats = 99 WHERE id = 1",
                "INSERT INTO plans VALUES (4, 'team', 5)",
                "DELETE FROM plans WHERE id = 3",
            ]
            .map(|sql| crate::db::write::Statement {
                sql: sql.into(),
                params: vec![],
                preview: sql.into(),
                together: None,
            });
            conn.commit("BEGIN TRANSACTION", &edits, &[]).unwrap();
            conn.raw().execute_batch("BEGIN; DELETE FROM plans").unwrap();
            println!("OTHER: committed");
            std::process::abort();
        }
        "import and crash" => bringing::import_and_crash(&path),
        what => panic!("{what}"),
    }
}

// ---- One engine for a file ----------------------------------------------------------------

/// The case that lost 100,000 rows with nothing said (23 Dec 2026): the file open
/// twice in one program, each writing. Here, by three names for the one file.
#[test]
fn however_a_file_is_reached_it_has_one_engine_and_loses_nothing() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t (who INTEGER, i INTEGER)");
    let mut names =
        vec![path.clone(), place.at("./../").join(place.0.path().file_name().unwrap()).join("f.duckdb")];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&path, place.at("link")).unwrap();
        std::fs::hard_link(&path, place.at("hard")).unwrap();
        names.extend([place.at("link"), place.at("hard")]);
    }
    let held: Vec<Held> = names.iter().map(|n| engine::open(n, true).unwrap()).collect();
    let count = held.len();
    std::thread::scope(|s| {
        for (who, held) in held.into_iter().enumerate() {
            s.spawn(move || {
                let conn = held.connect().unwrap();
                for from in (0..50_000).step_by(10_000) {
                    let sql =
                        format!("INSERT INTO t SELECT {who}, i FROM range({from}, {}) r(i)", from + 10_000);
                    conn.raw().execute_batch(&sql).unwrap();
                }
            });
        }
    });
    assert!(!engine::has(&path), "all let go");
    let after = Connection::open(&path).unwrap();
    let kept: i64 = after.query_row("SELECT count(DISTINCT (who, i)) FROM t", [], |r| r.get(0)).unwrap();
    assert_eq!(kept, 50_000 * count as i64);
}

/// It's open while anything holds it, a running query's connection included, and
/// closed as the last lets go, so that another program can have it at once.
#[test]
fn it_closes_with_the_last_that_holds_it() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let first = engine::open(&path, false).unwrap();
    let second = first.clone();
    let conn = second.connect().unwrap();
    drop(first);
    assert!(engine::has(&path) && !others_can_change(&path));
    drop(second);
    assert!(engine::has(&path) && !others_can_change(&path), "its connection still reads");
    assert_eq!(one(&conn, "SELECT i FROM t"), Ok("1".into()));
    drop(conn);
    assert!(!engine::has(&path) && others_can_change(&path));
}

/// The trap: on a Mac and Linux, this program closing the file any other way drops
/// DuckDB's lock with nothing said. Opening it again, in whichever way, and being
/// refused must not: none of them may touch the file while an engine has it.
#[test]
fn nothing_here_costs_it_its_lock() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let held = engine::open(&path, false).unwrap();
    assert!(!others_can_change(&path));
    drop(engine::open(&path, false).unwrap());
    assert!(engine::open(&path, true).is_err());
    assert!(engine::has(&path));
    drop(held.clone().connect().unwrap());
    assert!(!others_can_change(&path), "another program could have changed it under us");
    // That the trap is there, or this proves nothing.
    #[cfg(unix)]
    {
        drop(std::fs::File::open(&path).unwrap());
        assert!(others_can_change(&path), "the system no longer does this; the rule can go");
    }
}

/// Opened as SQLite's by mistake, it's turned away before SQLite looks at it.
#[tokio::test]
async fn sqlite_never_looks_at_a_file_duckdb_has() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let mut draft = crate::model::Draft::new();
    draft.set_driver(crate::model::Driver::Sqlite);
    draft.path = path.display().to_string();
    let config = draft.to_config(false).unwrap();
    let held = engine::open(&path, false).unwrap();
    for refused in [crate::db::open(&config, None).await.err(), crate::db::test(&config, None).await.err()] {
        let refused = refused.unwrap();
        assert_eq!(refused.message, "f.duckdb isn't a SQLite database");
        assert_eq!(refused.hint.unwrap(), "It's a DuckDB file: pick DuckDB at the top right.");
    }
    assert!(!others_can_change(&path));
    drop(held);
    // Let go, SQLite turns it away itself, and it's said the same.
    let refused = crate::db::open(&config, None).await.err().unwrap();
    assert_eq!(refused.message, "f.duckdb isn't a SQLite database");
    std::fs::write(&path, "neither one of them, and long enough to be asked about".repeat(20)).unwrap();
    let refused = crate::db::open(&config, None).await.err().unwrap();
    assert_eq!(refused.hint.unwrap(), "This file doesn't look like a SQLite database.");
}

/// The other way round: DuckDB's picked for a file a window has open as SQLite's, in the
/// middle of a change. A look at it would let another program change it too.
#[tokio::test]
async fn duckdb_never_looks_at_a_file_sqlite_has() {
    use crate::model::Driver::{Duckdb, Sqlite};
    let place = Place::new();
    let path = place.at("shop.db");
    crate::sample::create_sqlite(&path, 25).await.unwrap();
    let of = |driver, path: &Path| {
        let mut draft = crate::model::Draft::new();
        draft.set_driver(driver);
        draft.path = path.display().to_string();
        draft.to_config(false).unwrap()
    };
    let (session, _) = crate::db::open(&of(Sqlite, &path), None).await.unwrap();
    let mut console = session.console().await.unwrap();
    for sql in ["BEGIN IMMEDIATE", "DELETE FROM plans"] {
        crate::db::query::run(&mut console, sql, None).await.unwrap();
    }
    assert_eq!(others_say("change a SQLite file", &path), "locked");
    let link = place.at("link.duckdb");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&path, &link).unwrap();
    #[cfg(not(unix))]
    std::fs::hard_link(&path, &link).unwrap();
    for (path, name) in [(&path, "shop.db"), (&link, "link.duckdb")] {
        let config = of(Duckdb, path);
        for refused in
            [crate::db::open(&config, None).await.err(), crate::db::test(&config, None).await.err()]
        {
            let refused = refused.unwrap();
            assert_eq!(refused.message, format!("{name} isn't a DuckDB file"));
            assert_eq!(refused.hint.unwrap(), "It's a SQLite database: pick SQLite at the top right.");
        }
    }
    assert_eq!(others_say("change a SQLite file", &path), "locked", "it was looked at");
    // That the trap is there, or this proves nothing.
    #[cfg(unix)]
    {
        drop(std::fs::File::open(&path).unwrap());
        assert_eq!(others_say("change a SQLite file", &path), "opened", "the rule can go");
    }
    console.discard();
    session.close().await;
    drop(session);
    assert!(!engine::sqlite_has(&path), "let go with its window");
    // Looked at then, and it's said the same.
    let refused = crate::db::open(&of(Duckdb, &path), None).await.err().unwrap();
    assert_eq!(refused.message, "shop.db isn't a DuckDB file");
}

#[test]
fn it_s_open_one_way_at_a_time() {
    let place = Place::new();
    let path = place.make("sales.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let said = |f: crate::db::Failure| (f.message, f.hint.unwrap());
    let held = engine::open(&path, false).unwrap();
    assert!(!held.can_change());
    let (message, hint) = said(engine::open(&path, true).err().unwrap());
    assert_eq!(message, "sales.duckdb is open read-only in another window");
    assert_eq!(hint, "Close that window first to open it for changes.");
    drop(held);
    let held = engine::open(&path, true).unwrap();
    assert!(held.can_change());
    let (message, _) = said(engine::open(&path, false).err().unwrap());
    assert_eq!(message, "sales.duckdb is open for changes in another window");
}

// ---- The file is as it was ------------------------------------------------------------------

/// Read-only, not a byte of it changes, nor of the rows a crash left beside it,
/// which are read all the same; and nothing's left in its folder.
#[test]
fn reading_changes_nothing_even_after_a_crash() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT range AS i FROM range(1000)");
    let mut crashed = another_program("crash", &path);
    assert_eq!(heard(&mut crashed), "crashed");
    crashed.wait().unwrap();
    let files = place.files();
    assert_eq!(files, ["f.duckdb", "f.duckdb.wal"], "the crash left its rows beside the file");
    let bytes = || files.iter().map(|f| std::fs::read(place.at(f)).unwrap()).collect::<Vec<_>>();
    let before = bytes();
    let conn = reading(&path);
    assert_eq!(one(&conn, "SELECT count(*) FROM t"), Ok("1500".into()));
    assert!(conn.run("DELETE FROM t", None).is_err());
    drop(conn);
    assert_eq!(place.files(), files);
    assert!(bytes() == before, "the file or what's beside it changed");
}

/// One an older DuckDB made stays one it can open, though a newer one changed it.
#[test]
fn an_older_file_is_never_upgraded() {
    let place = Place::new();
    let path = place.at("old.duckdb");
    let config = duckdb::Config::default().with("storage_compatibility_version", "v1.0.0").unwrap();
    Connection::open_with_flags(&path, config)
        .unwrap()
        .execute_batch("CREATE TABLE t AS SELECT 1 AS i")
        .unwrap();
    let version = |conn: &Conn| {
        let sql = "SELECT tags['storage_version'] FROM duckdb_databases() WHERE NOT internal";
        one(conn, sql).unwrap()
    };
    let made = version(&reading(&path));
    assert!(made.starts_with("v1.0.0"), "{made}");
    let conn = engine::open(&path, true).unwrap().connect().unwrap();
    conn.raw().execute_batch("INSERT INTO t VALUES (2); CREATE TABLE u AS SELECT 3 AS j").unwrap();
    drop(conn);
    assert_eq!(version(&reading(&path)), made);
}

/// DuckDB's own choice is a folder beside the file, read-only or not.
#[test]
fn what_doesnt_fit_in_memory_never_goes_beside_the_file() {
    let place = Place::new();
    let path = place.make(
        "f.duckdb",
        "CREATE TABLE t AS SELECT i, hash(i) AS h, repeat('x', 100) AS s FROM range(300000) r(i)",
    );
    let conn = reading(&path);
    let folder = PathBuf::from(one(&conn, "SELECT current_setting('temp_directory')").unwrap());
    assert!(!folder.starts_with(place.0.path()) && folder.is_dir(), "{folder:?}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "it's the user's rows: nobody else may read them");
    }
    assert_eq!(place.files(), ["f.duckdb"]);
    drop(conn);
    assert!(!folder.exists(), "gone with the engine");
}

// ---- Shut in ---------------------------------------------------------------------------------

/// Every way out of the file, or to change it, on a connection a person's own SQL
/// runs on: refused, and nothing's written anywhere.
#[test]
fn nothing_gets_out_or_changes_a_file_opened_to_read() {
    let place = Place::new();
    let secret = place.at("secret.csv");
    std::fs::write(&secret, "a,b\n1,2\n").unwrap();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i; CREATE SEQUENCE s");
    let before = std::fs::read(&path).unwrap();
    let files = place.files();
    let conn = reading(&path);
    let mut through = Vec::new();
    let (secret, out) = (secret.display(), place.at("out").display().to_string());
    for sql in [
        // Changing it.
        "INSERT INTO t VALUES (2)".to_owned(),
        "UPDATE t SET i = 2".into(),
        "DELETE FROM t".into(),
        "TRUNCATE t".into(),
        "DROP TABLE t".into(),
        "ALTER TABLE t ADD COLUMN j INTEGER".into(),
        "CREATE TABLE u (i INTEGER)".into(),
        "CREATE INDEX x ON t (i)".into(),
        "WITH gone AS (DELETE FROM t RETURNING i) SELECT * FROM gone".into(),
        "SELECT nextval('s')".into(),
        // Reading other files.
        format!("SELECT * FROM '{secret}'"),
        format!("SELECT * FROM read_csv('{secret}')"),
        format!("SELECT * FROM read_text('{secret}')"),
        format!("SELECT * FROM read_blob('{secret}')"),
        format!("SELECT * FROM glob('{secret}')"),
        format!("SELECT * FROM t WHERE i IN (SELECT a FROM '{secret}')"),
        format!("SELECT * FROM sniff_csv('{secret}')"),
        "SELECT * FROM read_csv('https://example.com/a.csv')".into(),
        // Writing them.
        format!("COPY t TO '{out}.csv'"),
        format!("COPY (SELECT 1) TO '{out}.csv'"),
        format!("EXPORT DATABASE '{out}'"),
        format!("ATTACH '{out}.duckdb'"),
        format!("ATTACH '{out}.duckdb' AS o (READ_ONLY)"),
        // Fetching code.
        "INSTALL httpfs".into(),
        "LOAD httpfs".into(),
        "INSTALL httpfs FROM community".into(),
        "FORCE INSTALL icu".into(),
        // Undoing any of it.
        "SET enable_external_access = true".into(),
        "SET lock_configuration = false".into(),
        "RESET lock_configuration".into(),
        "SET allowed_configs = ['enable_external_access']".into(),
        "SET allowed_directories = ['/']".into(),
        "SET temp_directory = '/tmp'".into(),
        "SET autoinstall_known_extensions = true".into(),
        "SET allow_community_extensions = true".into(),
        "PRAGMA enable_profiling = 'json'".into(),
        format!("SET profiling_output = '{out}'"),
        format!("SET log_query_path = '{out}'"),
    ] {
        if let Ok(let_through) = conn.run(&sql, None) {
            through.push(format!("{sql}: {let_through:?}"));
        }
    }
    assert!(through.is_empty(), "{through:#?}");
    // With nothing waiting to be written these are let through, and do nothing: see below.
    for sql in ["CHECKPOINT", "VACUUM", "VACUUM t", "ANALYZE"] {
        conn.run(sql, None).unwrap_or_else(|e| panic!("{sql}: {}", e.message()));
    }
    drop(conn);
    assert_eq!(place.files(), files, "something was written");
    assert!(std::fs::read(&path).unwrap() == before);
}

/// Several statements at once are refused: DuckDB would run all but the last as it
/// prepares them, whatever became of the last.
#[test]
fn only_one_statement_ever_runs() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let conn = engine::open(&path, true).unwrap().connect().unwrap();
    for sql in [
        "DELETE FROM t; SELECT 1",
        "SELECT 1; DELETE FROM t",
        "DELETE FROM t;; SELECT 1;",
        ";DELETE FROM t; SELEC",
    ] {
        assert!(conn.run(sql, None).is_err(), "{sql}");
        assert!(
            conn.rows(sql, &[], &mut |_| Ok(())).is_err() && conn.whole(sql, &mut |_| Ok(())).is_err(),
            "{sql}"
        );
    }
    assert!(conn.run(" ; -- nothing\n", None).is_err());
    assert_eq!(one(&conn, "SELECT count(*) FROM t"), Ok("1".into()), "a statement ran");
    for sql in ["SELECT ';'", "SELECT 1; -- ; and a comment", "SELECT $$;$$ /* ; */;"] {
        assert!(conn.run(sql, None).is_ok(), "{sql}");
    }
}

/// Its way of showing and sorting is a person's own to set, on their connection alone.
#[test]
fn a_time_zone_set_in_one_tab_stays_there() {
    let place = Place::new();
    let path =
        place.make("f.duckdb", "CREATE TABLE t AS SELECT TIMESTAMPTZ '2026-12-24 12:00:00+00' AS seen");
    let held = engine::open(&path, false).unwrap();
    let (mine, other) = (held.connect().unwrap(), held.connect().unwrap());
    let zone = |c: &Conn| one(c, "SELECT current_setting('TimeZone')").unwrap();
    let before = zone(&other);
    mine.run("SET TimeZone = 'Pacific/Apia'", None).unwrap();
    assert_eq!(zone(&mine), "Pacific/Apia");
    assert!(one(&mine, "SELECT seen FROM t").unwrap().starts_with("2026-12-25 01:00:00"));
    assert_eq!(zone(&other), before, "another tab's changed with it");
    assert_eq!(zone(&held.connect().unwrap()), before, "and a new one's");
}

// ---- When it won't open -------------------------------------------------------------------------

#[test]
fn another_program_with_the_file_is_named() {
    let place = Place::new();
    let path = place.make("sales.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let program = std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().into_owned();
    let end = |mut child: std::process::Child| {
        drop(child.stdin.take());
        child.wait().unwrap();
    };
    let mut writer = another_program("hold to change", &path);
    heard(&mut writer);
    for change in [false, true] {
        let refused = engine::open(&path, change).err().unwrap();
        assert_eq!(refused.message, "sales.duckdb is open in another program", "{change}");
        let who = format!("{program} (process {}) has it open to change", writer.id());
        assert!(refused.hint.as_ref().unwrap().starts_with(&who), "{refused:?}");
    }
    end(writer);
    let mut reader = another_program("hold to read", &path);
    heard(&mut reader);
    let refused = engine::open(&path, true).err().unwrap();
    assert_eq!(refused.message, "Another program is reading sales.duckdb");
    assert!(refused.hint.as_ref().unwrap().contains(&format!("process {}", reader.id())), "{refused:?}");
    assert_eq!(one(&reading(&path), "SELECT i FROM t"), Ok("1".into()), "but it can be read alongside");
    end(reader);
    drop(engine::open(&path, true).unwrap());
}

/// As DuckDB says it on Windows, where who has the file comes on a line of its own, and what
/// Windows says is in the computer's language, so its number is what's gone by.
#[test]
fn a_file_windows_keeps_us_out_of_says_who_has_it_or_why() {
    let told = |said: &str, change, number| {
        let refused = engine::told(said, "sales.duckdb", change, number);
        (refused.message, refused.hint.unwrap_or_default())
    };
    let file = "IO Error: Cannot open file \"C:\\Users\\ada\\sales.duckdb\": ";
    let english = "The process cannot access the file because it is being used by another process.\r\n";
    let german = "Der Prozess kann nicht auf die Datei zugreifen, da sie von einem anderen Prozess verwendet wird.\r\n";
    let by = "\n\nFile is already open in \nC:\\Program Files\\DuckDB (2)\\duckdb.exe (PID 4312)\nC:\\other.exe (PID 7)";
    for words in [english, german] {
        let named = format!("{file}{words}{by}");
        for number in [Some(engine::IN_USE), None] {
            let (message, hint) = told(&named, false, number);
            assert_eq!(message, "sales.duckdb is open in another program");
            assert!(
                hint.starts_with("duckdb.exe (process 4312) has it open to change, so nothing"),
                "{hint}"
            );
            // It could be looked at before this, so it's only being read.
            let (message, hint) = told(&named, true, number);
            assert_eq!(message, "Another program is reading sales.duckdb");
            assert!(hint.starts_with("duckdb.exe (process 4312) has it open, so it can't"), "{hint}");
        }
        // Windows doesn't always find out who.
        for change in [false, true] {
            let (message, hint) = told(&format!("{file}{words}"), change, Some(engine::IN_USE));
            assert_eq!(message, "sales.duckdb is open in another program");
            assert!(hint.starts_with("Another program has it open to change, so nothing"), "{hint}");
        }
    }
    // Let go just as DuckDB was asked who has it.
    assert_eq!(told("", false, Some(engine::IN_USE)).0, "sales.duckdb is open in another program");
    let (message, hint) = told(&format!("{file}Zugriff verweigert\r\n"), true, Some(engine::DENIED));
    assert_eq!(message, "You may read sales.duckdb, but not change it");
    assert_eq!(hint, "Tick Read-only to open it, or change its permissions.");
    // Anything else, as DuckDB says it.
    let other = format!("{file}The device is not ready.\r\n");
    assert_eq!(told(&other, true, Some(21)), (other.trim().to_owned(), String::new()));
}

/// Marked read-only, as a file from a CD or a colleague is, on every system.
#[test]
fn one_marked_read_only_opens_to_read_and_says_why_not_to_change() {
    let place = Place::new();
    let path = place.make("sales.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let mut may = std::fs::metadata(&path).unwrap().permissions();
    may.set_readonly(true);
    std::fs::set_permissions(&path, may).unwrap();
    if std::fs::File::options().append(true).open(&path).is_ok() {
        return; // Run by one who may write anywhere.
    }
    let refused = engine::open(&path, true).err().unwrap();
    assert_eq!(refused.message, "You may read sales.duckdb, but not change it");
    assert_eq!(refused.hint.as_deref(), Some("Tick Read-only to open it, or change its permissions."));
    assert_eq!(one(&reading(&path), "SELECT i FROM t"), Ok("1".into()));
}

/// None of these is opened, so none is changed: DuckDB would make an empty file a
/// database of its own.
#[tokio::test]
async fn a_file_of_another_kind_is_said_to_be_one_and_left_alone() {
    let place = Place::new();
    crate::sample::create_sqlite(&place.at("shop.db"), 3).await.unwrap();
    std::fs::write(place.at("notes.txt"), "Not a database, but longer than sixteen bytes.").unwrap();
    std::fs::write(place.at("empty.duckdb"), "").unwrap();
    for (name, hint) in [
        ("shop.db", "It's a SQLite database: pick SQLite at the top right."),
        ("notes.txt", "Check that it's the file you meant."),
        ("empty.duckdb", "It's empty."),
    ] {
        let before = std::fs::read(place.at(name)).unwrap();
        for change in [false, true] {
            let refused = engine::open(&place.at(name), change).err().unwrap();
            assert_eq!(refused.message, format!("{name} isn't a DuckDB file"));
            assert_eq!(refused.hint.as_deref(), Some(hint));
        }
        assert!(std::fs::read(place.at(name)).unwrap() == before, "{name}");
    }
    assert!(engine::open(&place.at("nowhere.duckdb"), true).is_err());
    assert_eq!(place.files(), ["empty.duckdb", "notes.txt", "shop.db"], "nor is one made");
}

/// As a later DuckDB would leave it, or one from long before: the version in its first
/// bytes past those DuckDB reads, or short of them.
#[test]
fn a_file_too_new_or_too_old_says_which() {
    let place = Place::new();
    for (version, says) in [
        (5000u64, "future.duckdb needs a newer DuckDB"),
        (51, "future.duckdb is from a DuckDB too old to read"),
    ] {
        let path = place.at("future.duckdb");
        let _ = std::fs::remove_file(&path);
        place.make("future.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[12..20].copy_from_slice(&version.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        // With its first block's checksum right again, as DuckDB says it should be.
        let said = Connection::open(&path).err().unwrap().to_string();
        let sum = said.split_once("computed checksum ").unwrap().1.split(' ').next().unwrap();
        bytes[0..8].copy_from_slice(&sum.parse::<u64>().unwrap().to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        for change in [false, true] {
            let refused = engine::open(&path, change).err().unwrap();
            assert_eq!(refused.message, says, "{refused:?}");
        }
        assert!(std::fs::read(&path).unwrap() == bytes, "and it's left as it was");
    }
}

// ---- What's read ------------------------------------------------------------------------------------

/// Every type DuckDB has, its largest, smallest and missing values, as DuckDB itself
/// prints each: what a query tab shows and what an export writes.
#[test]
fn every_type_reads_as_duckdb_prints_it() {
    let place = Place::new();
    let conn = reading(&place.make("f.duckdb", "CREATE TABLE t AS SELECT * FROM test_all_types()"));
    let shown = conn.run("SELECT * FROM t", None).unwrap();
    assert!(shown.columns.len() > 50 && shown.rows.len() == 3, "{:?}", shown.columns);
    let casts: Vec<_> = shown.columns.iter().map(|c| format!("CAST(\"{c}\" AS VARCHAR)")).collect();
    let mut printed = Vec::new();
    let sql = format!("SELECT {} FROM t", casts.join(", "));
    conn.rows(&sql, &[], &mut |row| {
        printed.push(row);
        Ok(())
    })
    .unwrap();
    let mut whole = Vec::new();
    conn.whole("SELECT * FROM t", &mut |row| {
        whole.push(row);
        Ok(())
    })
    .unwrap();
    assert_eq!(whole, printed);
    for (row, printed) in shown.rows.iter().zip(&printed) {
        for ((cell, printed), name) in row.iter().zip(printed).zip(&shown.columns) {
            let cut = printed
                .as_ref()
                .map(|p| p.chars().take(crate::db::browse::CELL_CHARS + 1).collect::<String>());
            assert_eq!(cell.as_deref(), cut.as_deref(), "{name}");
        }
    }
}

/// Names as written, two alike among them, types as DuckDB names them; and each kind
/// of statement that gives rows.
#[test]
fn a_query_keeps_its_names_types_and_order() {
    let place = Place::new();
    let conn =
        reading(&place.make("f.duckdb", "CREATE TABLE t AS SELECT i, hash(i) AS h FROM range(200000) r(i)"));
    let out = conn.run("SELECT 1 AS a, 2.5 AS a, [1, 2] AS \"A b\" -- the end", None).unwrap();
    assert_eq!(out.columns, ["a", "a", "A b"]);
    assert_eq!(out.types, ["INTEGER", "DECIMAL(2,1)", "INTEGER[]"]);
    let out = conn.run("SELECT h FROM t ORDER BY h DESC", Some(1000)).unwrap();
    assert_eq!((out.total, out.rows.len()), (200_000, 1000));
    let kept: Vec<u64> = out.rows.iter().map(|r| r[0].as_deref().unwrap().parse().unwrap()).collect();
    assert!(kept.is_sorted_by(|a, b| a >= b));
    let mut all = Vec::new();
    conn.whole("SELECT h FROM t ORDER BY h", &mut |row| {
        all.push(row[0].clone().unwrap().parse::<u64>().unwrap());
        Ok(())
    })
    .unwrap();
    assert!(all.len() == 200_000 && all.is_sorted());
    for sql in [
        "VALUES (1), (2)",
        "FROM t LIMIT 1",
        "TABLE t LIMIT 1",
        "SHOW TABLES",
        "DESCRIBE t",
        "SUMMARIZE t",
        "EXPLAIN SELECT 1",
        "PRAGMA table_info('t')",
        "CALL pragma_version()",
        "WITH q AS (SELECT 1) FROM q",
        "PIVOT (SELECT 1 AS k, 2 AS v) ON k USING sum(v)",
    ] {
        let out = conn.run(sql, None).unwrap_or_else(|e| panic!("{sql}: {}", e.message()));
        assert!(!out.columns.is_empty() && out.total > 0, "{sql}: {out:?}");
    }
    assert_eq!(
        conn.run("SELECT * FROM t WHERE false", None).unwrap().columns,
        ["i", "h"],
        "with no rows too"
    );
}

/// What's wrong is said of the person's own words, with none of ours in it.
#[test]
fn a_mistake_is_told_of_the_sql_as_written() {
    let place = Place::new();
    let conn = reading(&place.make("f.duckdb", "CREATE TABLE t AS SELECT 'x' AS s"));
    for (sql, says) in [
        ("SELEC 1", "syntax error at or near \"SELEC\""),
        ("SELECT nope FROM t", "column \"nope\" not found"),
        ("SELECT * FROM nowhere", "nowhere does not exist"),
        // Found only as it runs, in ours.
        ("SELECT s::INTEGER FROM t", "Could not convert string 'x' to INT32"),
    ] {
        let said = conn.run(sql, None).unwrap_err().message();
        assert!(
            said.contains(says) && !said.contains("COLUMNS(*)") && !said.contains("LINE "),
            "{sql}: {said}"
        );
    }
}

// ---- Stop ------------------------------------------------------------------------------------------------

async fn stopped_after(wait: Duration, sql: &'static str) -> (Duration, String) {
    let place = Place::new();
    let conn = reading(&place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i"));
    let stop = Stop::new();
    let asking = tokio::spawn({
        let stop = stop.clone();
        async move {
            tokio::time::sleep(wait).await;
            let at = Instant::now();
            stop.ask().await.unwrap();
            at
        }
    });
    let (conn, done) = working(conn, Some(&stop), move |c| c.run(sql, None)).await;
    let took = asking.await.unwrap().elapsed();
    let conn = conn.expect("the connection's still good");
    assert_eq!(one(&conn, "SELECT 'fine'"), Ok("fine".into()), "the next query isn't stopped by it");
    (took, done.map(|o| format!("{o:?}")).unwrap_or_else(|e| e.message()))
}

/// Whenever it's asked: DuckDB forgets one that comes as the query is starting, so
/// it's asked again.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_is_stopped_whenever_it_s_asked() {
    for wait in [0, 1, 5, 200] {
        let (took, said) = stopped_after(Duration::from_millis(wait), ENDLESS).await;
        assert!(took < PROMPTLY && said == "Stopped.", "after {wait} ms: {took:?} {said}");
    }
}

/// Stopped halfway through its rows, it says so: never the rows so far as if they
/// were all.
#[tokio::test(flavor = "multi_thread")]
async fn rows_cut_short_are_never_taken_for_all() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let stop = Stop::new();
    let mut read = 0;
    let done = stream(reading(&path), "SELECT i FROM range(100000000) r(i)".into(), true, &stop, &mut |_| {
        read += 1;
        if read == 5000 {
            let stop = stop.clone();
            tokio::spawn(async move { stop.ask().await });
        }
        Ok(())
    })
    .await;
    assert_eq!(done.unwrap_err().message, "Stopped.");
    assert!((5000..100_000_000).contains(&read));
}

/// Let go by a time limit, it's stopped, not left using the computer; and other
/// connections go on.
#[tokio::test(flavor = "multi_thread")]
async fn work_nobody_waits_for_is_stopped() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let held = engine::open(&path, false).unwrap();
    let ended = Arc::new(Mutex::new(None));
    let seen = ended.clone();
    let work = working(held.connect().unwrap(), None, move |c| {
        let done = c.run(ENDLESS, None);
        *seen.lock().unwrap() = Some(done.is_err());
        done
    });
    assert!(tokio::time::timeout(Duration::from_millis(100), work).await.is_err());
    assert_eq!(one(&held.connect().unwrap(), "SELECT i FROM t"), Ok("1".into()));
    let since = Instant::now();
    while ended.lock().unwrap().is_none() {
        assert!(since.elapsed() < PROMPTLY, "it still runs");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(*ended.lock().unwrap(), Some(true));
}

/// A disk that fills up while exporting: the reading ends, with the disk's reason.
#[tokio::test(flavor = "multi_thread")]
async fn an_export_that_can_t_be_written_ends_the_reading() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let full = || crate::db::Failure::plain("No space left on device");
    let mut read = 0;
    let started = Instant::now();
    let done =
        stream(reading(&path), "SELECT i FROM range(100000000) r(i)".into(), true, &Stop::new(), &mut |_| {
            read += 1;
            if read < 1000 { Ok(()) } else { Err(full()) }
        })
        .await;
    assert_eq!(done.unwrap_err().message, "No space left on device");
    assert!(started.elapsed() < PROMPTLY);
    let since = Instant::now();
    while engine::has(&path) {
        assert!(since.elapsed() < PROMPTLY, "its connection's still held");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A panic in the work is its own end, not the app's, and Stop doesn't wait for it.
#[tokio::test(flavor = "multi_thread")]
async fn work_that_panics_ends_only_itself() {
    let place = Place::new();
    let path = place.make("f.duckdb", "CREATE TABLE t AS SELECT 1 AS i");
    let stop = Stop::new();
    let (conn, done) =
        working(reading(&path), Some(&stop), |_| -> Result<(), Trouble> { panic!("on purpose") }).await;
    assert!(conn.is_none() && done.is_err());
    stop.ask().await.unwrap();
    assert!(!engine::has(&path), "and the file's let go");
    assert_eq!(one(&reading(&path), "SELECT i FROM t"), Ok("1".into()));
}
