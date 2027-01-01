//! The tests every database passes (reports/DuckDB and more databases.md, step 0).
//!
//! Each test is one body, run on every database: SQLite and DuckDB always, on a file of
//! its own, and each server when its variable names a test server and
//! `OTTOSQL_TEST_WRITE=1` is set, since the tests make, change and drop tables.
//! PostgreSQL is named by `OTTOSQL_TEST_PG_WRITE`, never `OTTOSQL_TEST_PG`, which
//! may be a server with real data on it; MySQL by `OTTOSQL_TEST_MYSQL`; MariaDB by
//! `OTTOSQL_TEST_MARIADB`; ClickHouse by `OTTOSQL_TEST_CLICKHOUSE`, and the oldest version
//! OttoSQL works with by `OTTOSQL_TEST_CLICKHOUSE_OLDEST`, as each takes what the other refuses.
//!
//! They use only what the app's features use: `db::open`, sessions, and the
//! functions in `db`. Tables are made and checked through a query tab's console,
//! as a person would, never by reaching into how a session holds its connections,
//! so the tests hold however that changes; a new database runs them all once
//! `every_database!` knows it.
//!
//! Each test's tables start with a prefix of its own (`ottosql_e<hash>_`), so
//! tests running side by side never see each other's, and each drops what it
//! made, before it starts too, in case a failed run left some behind.

mod common;

use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ottosql::db::alter::{self, Alter, ColumnRef};
use ottosql::db::browse::{self, TableInfo};
use ottosql::db::bytes::{Form, Holds, Takes, Value};
use ottosql::db::clause::RowsView;
use ottosql::db::query::{self, Console};
use ottosql::db::stop::Stop;
use ottosql::db::stored::Whole;
use ottosql::db::{self, check, export, import, relations, routines, structure, values, write};
use ottosql::from_url;
use ottosql::model::{ConnectionConfig, Draft, Driver, Environment};
use ottosql::workspace::ChangeSet;
use tokio::sync::Mutex;

/// How long any one test may take, so a Stop that fails can't hang the run.
const LIMIT: Duration = Duration::from_secs(120);

/// Tests that read something of the whole database, which the others change as
/// they run side by side: each runs on its database while no other test does.
const ALONE: &[&str] = &[
    "the_schema_mark_follows_the_schema_not_the_rows",
    // PostgreSQL can't describe a table that's dropped while it's asked about all of them.
    "the_ai_is_told_the_schema_and_never_a_row",
    "a_key_to_or_from_a_partitioned_table_is_listed_once",
];

/// The tests that aren't ClickHouse's, and why: the first ones never will be, and each of the
/// others waits for its step of reports/ClickHouse.md, which takes it off this list.
const NOT_CLICKHOUSE_S: &[(&str, &str)] = &[
    (
        "structure_describes_columns_keys_indexes_and_foreign_keys",
        "it has no foreign keys and no unique indexes; what its tables have instead is in its driver's tests",
    ),
    ("a_key_to_or_from_a_partitioned_table_is_listed_once", "it has no foreign keys"),
    ("relations_show_both_ends_of_a_foreign_key", "it has no foreign keys"),
    ("a_query_tab_keeps_its_transaction", "it has no transactions"),
    ("autocomplete_knows_the_row_an_upsert_was_to_insert", "it has no upserts"),
    ("a_row_numbered_0_loads_back_as_0", "it numbers no rows 1, 2, 3"),
    ("a_trigger_doesnt_run_over_the_rows_loaded", "it has no triggers"),
    ("bytes_in_a_file_find_the_rows_that_have_them", "an import finds no row by a key, as none is unique"),
    ("bytes_typed_in_a_cell_are_those_bytes", "it has no type for bytes: its text can be any"),
    (
        "a_name_taken_in_a_commit_that_fails_loses_nothing",
        "what's deleted goes in a statement of its own, before what can fail on the rows",
    ),
];

/// Whether `test` isn't to run on this database at all, and says why.
fn left_out(kind: Kind, test: &str) -> bool {
    let why = NOT_CLICKHOUSE_S.iter().find(|(name, _)| kind == Kind::Clickhouse && *name == test);
    if let Some((_, why)) = why {
        eprintln!("not on ClickHouse: {why}");
    }
    why.is_some()
}

/// A test that's renamed or gone would leave its reason behind.
#[test]
fn only_tests_there_are_can_be_left_out() {
    for (name, _) in NOT_CLICKHOUSE_S {
        assert!(TESTS.contains(name), "{name}");
    }
}

/// Each server's turns: the others share them, a test in [`ALONE`] waits for its own.
static TURNS: std::sync::LazyLock<[tokio::sync::RwLock<()>; 7]> =
    std::sync::LazyLock::new(|| std::array::from_fn(|_| tokio::sync::RwLock::new(())));

#[allow(dead_code)]
enum Turn {
    Shared(tokio::sync::RwLockReadGuard<'static, ()>),
    Alone(tokio::sync::RwLockWriteGuard<'static, ()>),
}

async fn take_turn(on: On, test: &str) -> Turn {
    let turns = &TURNS[on as usize];
    if ALONE.contains(&test) { Turn::Alone(turns.write().await) } else { Turn::Shared(turns.read().await) }
}

/// Where these tests run: on each database, and on two versions of ClickHouse.
#[derive(Clone, Copy)]
enum On {
    Sqlite,
    Postgres,
    Mysql,
    Mariadb,
    Duckdb,
    Clickhouse,
    ClickhouseOldest,
}

impl On {
    fn kind(self) -> Kind {
        match self {
            On::Sqlite => Kind::Sqlite,
            On::Postgres => Kind::Postgres,
            On::Mysql => Kind::Mysql,
            On::Mariadb => Kind::Mariadb,
            On::Duckdb => Kind::Duckdb,
            On::Clickhouse | On::ClickhouseOldest => Kind::Clickhouse,
        }
    }

    /// The variable naming its test server; a file needs none.
    fn server_var(self) -> Option<&'static str> {
        match self {
            On::Sqlite | On::Duckdb => None,
            On::Postgres => Some("OTTOSQL_TEST_PG_WRITE"),
            On::Mysql => Some("OTTOSQL_TEST_MYSQL"),
            On::Mariadb => Some("OTTOSQL_TEST_MARIADB"),
            On::Clickhouse => Some("OTTOSQL_TEST_CLICKHOUSE"),
            On::ClickhouseOldest => Some("OTTOSQL_TEST_CLICKHOUSE_OLDEST"),
        }
    }
}

/// One database these tests run on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Sqlite,
    Postgres,
    Mysql,
    Mariadb,
    Duckdb,
    Clickhouse,
}

impl Kind {
    fn driver(self) -> Driver {
        match self {
            Kind::Sqlite => Driver::Sqlite,
            Kind::Postgres => Driver::Postgres,
            Kind::Mysql => Driver::Mysql,
            Kind::Mariadb => Driver::Mariadb,
            Kind::Duckdb => Driver::Duckdb,
            Kind::Clickhouse => Driver::Clickhouse,
        }
    }

    /// Said after CREATE TABLE, so text holds any character.
    fn table_options(self) -> &'static str {
        match self {
            Kind::Mysql | Kind::Mariadb => " DEFAULT CHARSET=utf8mb4",
            Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => "",
        }
    }

    /// A text column with room for a very long value (MySQL's TEXT stops at 64 KB).
    fn long_text(self) -> &'static str {
        match self {
            Kind::Mysql | Kind::Mariadb => "LONGTEXT",
            Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => "TEXT",
        }
    }

    /// A statement that runs for a long time unless it's stopped.
    fn slow(self) -> &'static str {
        match self {
            Kind::Sqlite => {
                "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 2000000000) \
                 SELECT count(*) FROM r"
            }
            Kind::Postgres => "SELECT pg_sleep(60)",
            Kind::Mysql | Kind::Mariadb => "SELECT SLEEP(60)",
            Kind::Duckdb => {
                "SELECT count(*) FROM range(1000000000) a, range(100000) b WHERE a.range % 7 = b.range % 5"
            }
            // Its own sleep stops at 3 s.
            Kind::Clickhouse => "SELECT count() FROM system.numbers WHERE NOT ignore(sipHash128(number))",
        }
    }

    /// MySQL's SLEEP answers 1 when it's cut short, where other statements fail.
    fn stopped_sleep_answers(self) -> bool {
        matches!(self, Kind::Mysql | Kind::Mariadb)
    }
}

/// A database for one test: a session as the app opens it, a console of its own
/// for setting up and checking, and the prefix its tables take.
struct Db {
    on: On,
    kind: Kind,
    /// As it names itself: "MariaDB 11.8.9".
    server: String,
    session: db::Session,
    /// What the session was opened with, to open another by.
    config: ConnectionConfig,
    password: Option<String>,
    admin: Mutex<Console>,
    prefix: String,
    _dir: Option<tempfile::TempDir>,
}

type Texts = Vec<Vec<Option<String>>>;

/// An exported row's values as they're written.
fn exported(row: Vec<Option<Whole>>) -> Vec<Option<String>> {
    row.into_iter().map(|v| v.map(|v| v.text)).collect()
}

impl Db {
    /// Opens the one `on` says for the test named `test`, or `None` when it isn't to run here.
    async fn open(on: On, test: &str) -> Option<Db> {
        let kind = on.kind();
        let (config, password, dir) = match on.server_var() {
            None => {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("every.db");
                // SQLite takes an empty file as a database of its own; DuckDB's has to be made.
                if kind == Kind::Duckdb {
                    drop(duckdb::Connection::open(&path).unwrap());
                } else {
                    std::fs::File::create(&path).unwrap();
                }
                let mut config = common::file_connection(kind.driver(), "every", &path);
                // The tests make what they look at.
                config.file.allow_changes = true;
                (config, None, Some(dir))
            }
            Some(var) => {
                if std::env::var("OTTOSQL_TEST_WRITE").as_deref() != Ok("1") {
                    eprintln!("OTTOSQL_TEST_WRITE not set; skipping");
                    return None;
                }
                let Some((config, password)) = common::config_from_env(var, kind.driver()) else {
                    eprintln!("{var} not set; skipping");
                    return None;
                };
                (config, Some(password), None)
            }
        };
        let (session, probe) =
            db::open(&config, password.clone()).await.unwrap_or_else(|f| panic!("{kind:?}: {f:?}"));
        let admin = session.console().await.unwrap_or_else(|f| panic!("{kind:?}: {f:?}"));
        let admin = Mutex::new(admin);
        if kind == Kind::Clickhouse {
            // A column is NOT NULL there unless it says otherwise, and the others' may be NULL.
            query::run(&mut *admin.lock().await, "SET data_type_default_nullable = 1", None).await.unwrap();
        }
        let db = Db {
            on,
            kind,
            server: probe.server,
            session,
            config,
            password,
            admin,
            prefix: prefix(test),
            _dir: dir,
        };
        db.drop_own().await;
        Some(db)
    }

    /// Whether it's a MariaDB from before that version, which lacks what came with it: the tests
    /// run on any it's given, from 10.3 on.
    fn mariadb_before(&self, version: [u32; 2]) -> bool {
        let Some(own) = self.server.strip_prefix("MariaDB ") else { return false };
        let mut parts = own.split('.').map(|part| part.parse::<u32>().unwrap());
        [parts.next().unwrap(), parts.next().unwrap()] < version
    }

    /// Drops what the test made, and closes its connections.
    async fn finish(self) {
        self.drop_own().await;
        self.session.close().await;
    }

    fn d(&self) -> ottosql::db::dialect::Dialect {
        self.session.dialect()
    }

    /// This test's name for `name`.
    fn t(&self, name: &str) -> String {
        format!("{}{name}", self.prefix)
    }

    /// The same, quoted for SQL.
    fn q(&self, name: &str) -> String {
        self.d().quote(&self.t(name))
    }

    /// A column's name quoted for SQL.
    fn c(&self, name: &str) -> String {
        self.d().quote(name)
    }

    fn text(&self, value: &str) -> String {
        self.d().text_literal(value)
    }

    /// `sql` as this database has it. The key of ClickHouse's tables has to be NOT NULL, which
    /// the others take it to be.
    fn spelled<'s>(&self, sql: &'s str) -> std::borrow::Cow<'s, str> {
        match self.kind {
            Kind::Clickhouse => sql.replace(" INTEGER PRIMARY KEY", " INTEGER NOT NULL PRIMARY KEY").into(),
            Kind::Sqlite | Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Duckdb => sql.into(),
        }
    }

    /// Runs `sql` on the test's own console; it must work.
    async fn exec(&self, sql: &str) {
        let sql = &*self.spelled(sql);
        let mut admin = self.admin.lock().await;
        query::run(&mut admin, sql, None).await.unwrap_or_else(|e| panic!("{:?}: {sql}\n{e:?}", self.kind));
    }

    /// Runs `sql` on the test's own console, for what may fail.
    async fn try_exec(&self, sql: &str) -> Result<query::Outcome, query::QueryError> {
        let mut admin = self.admin.lock().await;
        query::run(&mut admin, sql, None).await
    }

    /// The rows `sql` gives, as text.
    async fn rows(&self, sql: &str) -> Texts {
        let mut admin = self.admin.lock().await;
        let outcome = query::run(&mut admin, sql, None)
            .await
            .unwrap_or_else(|e| panic!("{:?}: {sql}\n{e:?}", self.kind));
        texts(&outcome.rows)
    }

    /// The first value `sql` gives.
    async fn one(&self, sql: &str) -> Option<String> {
        self.rows(sql).await.into_iter().next().and_then(|row| row.into_iter().next()).flatten()
    }

    /// An index, where a table can have one. ClickHouse's are in one order, their key's, and its
    /// indexes are of another kind.
    async fn index(&self, unique: &str, name: &str, table: &str, columns: &str) {
        match self.kind {
            Kind::Clickhouse => {}
            Kind::Sqlite | Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Duckdb => {
                self.exec(&format!("CREATE {unique}INDEX {} ON {table} ({columns})", self.q(name))).await;
            }
        }
    }

    /// The SQL that changes `set` in `table`'s rows. ClickHouse's own UPDATE wants a table made
    /// for it.
    fn update(&self, table: &str, set: &str, which: &str) -> String {
        match self.kind {
            Kind::Clickhouse => {
                format!("ALTER TABLE {table} UPDATE {set} WHERE {which} SETTINGS mutations_sync = 1")
            }
            Kind::Sqlite | Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Duckdb => {
                format!("UPDATE {table} SET {set} WHERE {which}")
            }
        }
    }

    /// How many values say which row one is, in a table with a key of one column. ClickHouse's
    /// key may be many rows' own, so there it's where a row is kept: its part, and its place in it.
    fn key_parts(&self) -> usize {
        match self.kind {
            Kind::Clickhouse => 2,
            Kind::Sqlite | Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Duckdb => 1,
        }
    }

    /// Has a column of ClickHouse's take NULL only where it's said to, as they do there.
    async fn as_declared(&self) {
        if self.kind == Kind::Clickhouse {
            self.exec("SET data_type_default_nullable = 0").await;
        }
    }

    /// Whether a column of this type can hold NULL at all: ClickHouse's lists and the like can't.
    fn takes_null(&self, type_name: &str) -> bool {
        let without = ["Array(", "Map(", "Tuple(", "Point"];
        self.kind != Kind::Clickhouse || !without.iter().any(|t| type_name.starts_with(t))
    }

    /// A type as a column that holds NULL has it, where it can.
    fn with_null(&self, type_name: &str) -> String {
        match self.kind {
            Kind::Clickhouse if !self.takes_null(type_name) => type_name.to_owned(),
            Kind::Clickhouse => match type_name.strip_prefix("LowCardinality(") {
                Some(inner) => format!("LowCardinality(Nullable({inner})"),
                None => format!("Nullable({type_name})"),
            },
            Kind::Sqlite | Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Duckdb => {
                format!("{type_name} NULL")
            }
        }
    }

    /// Said after a type for it to take NULL. Every column of ClickHouse's here does, that can.
    fn null(&self) -> &'static str {
        match self.kind {
            Kind::Clickhouse => "",
            Kind::Sqlite | Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Duckdb => " NULL",
        }
    }

    /// What a query tab says of a statement that changed `rows` of them: ClickHouse doesn't say
    /// how many.
    fn changed(&self, rows: u64) -> String {
        match (self.kind, rows) {
            (Kind::Clickhouse, _) => "Done · ".to_owned(),
            (_, 1) => "1 row affected".to_owned(),
            _ => format!("{rows} rows affected"),
        }
    }

    /// Commits staged edits, which have to land.
    async fn commit(&self, changes: &ChangeSet) {
        let statements: Vec<_> =
            changes.statements(self.d()).into_iter().flat_map(|t| t.statements).collect();
        let committed = write::commit(&self.session, &statements, &[]).await;
        committed.unwrap_or_else(|f| panic!("{:?}: {:?}", self.kind, f.failure));
    }

    async fn count(&self, table: &str) -> u64 {
        let n = self.one(&format!("SELECT count(*) FROM {}", self.q(table))).await.unwrap();
        n.parse().unwrap()
    }

    /// The tables and views this test made, as the app lists them.
    async fn own_tables(&self) -> Vec<TableInfo> {
        let all = browse::tables(&self.session).await.unwrap_or_else(|f| panic!("{:?}: {f:?}", self.kind));
        all.into_iter().filter(|t| t.table.name.starts_with(&self.prefix)).collect()
    }

    async fn table(&self, name: &str) -> TableInfo {
        let want = self.t(name);
        let own = self.own_tables().await;
        own.into_iter()
            .find(|t| t.table.name == want)
            .unwrap_or_else(|| panic!("{:?}: no table {want}", self.kind))
    }

    async fn shape(&self, info: &TableInfo) -> browse::Shape {
        browse::shape(&self.session, &info.table, None)
            .await
            .unwrap_or_else(|f| panic!("{:?}: {f:?}", self.kind))
    }

    /// A table of `n` people: id, name (`p01`…), score (1.5 for each id) and a
    /// note on odd ids.
    async fn people(&self, n: u64) -> TableInfo {
        self.exec(&format!(
            "CREATE TABLE {} (id INTEGER PRIMARY KEY, name VARCHAR(100) NOT NULL, score NUMERIC(10,2), note TEXT){}",
            self.q("people"),
            self.kind.table_options()
        ))
        .await;
        if n > 0 {
            let rows: Vec<String> = (1..=n)
                .map(|i| {
                    let note = if i % 2 == 1 { format!("'note {i}'") } else { "NULL".into() };
                    format!("({i}, 'p{i:02}', {:.2}, {note})", i as f64 * 1.5)
                })
                .collect();
            self.exec(&format!("INSERT INTO {} VALUES {}", self.q("people"), rows.join(", "))).await;
        }
        self.table("people").await
    }

    /// Drops every table and view this test made. A table a foreign key still
    /// points at can't go first, so it goes round until none are left.
    async fn drop_own(&self) {
        for _ in 0..6 {
            let own = self.own_tables().await;
            if own.is_empty() {
                return;
            }
            for info in own {
                let what = if info.table.is_view { "VIEW" } else { "TABLE" };
                let _ = self.try_exec(&format!("DROP {what} {}", self.d().quote(&info.table.name))).await;
            }
        }
    }
}

/// A prefix of the test's own, short enough for every database's names.
fn prefix(test: &str) -> String {
    let hash = test.bytes().fold(0x811c_9dc5_u32, |h, b| (h ^ u32::from(b)).wrapping_mul(0x0100_0193));
    format!("ottosql_e{:06x}_", hash & 0xff_ffff)
}

fn texts(rows: &[browse::Row]) -> Texts {
    rows.iter().map(|row| row.iter().map(|v| v.as_deref().map(str::to_owned)).collect()).collect()
}

fn col(shape: &browse::Shape, name: &str) -> usize {
    shape.columns.iter().position(|c| c.name == name).unwrap_or_else(|| panic!("no column {name}"))
}

/// The values of one column, row by row.
fn column(rows: &Texts, at: usize) -> Vec<Option<String>> {
    rows.iter().map(|row| row[at].clone()).collect()
}

fn some(values: &[&str]) -> Vec<Option<String>> {
    values.iter().map(|v| Some((*v).to_owned())).collect()
}

/// Runs each test on every database, as `<database>::<test>`.
macro_rules! every_database {
    ($($test:ident),* $(,)?) => {
        on_database!(Sqlite, sqlite, [$($test),*]);
        on_database!(Postgres, postgres, [$($test),*]);
        on_database!(Mysql, mysql, [$($test),*]);
        on_database!(Mariadb, mariadb, [$($test),*]);
        on_database!(Duckdb, duckdb_file, [$($test),*]);
        on_database!(Clickhouse, clickhouse, [$($test),*]);
        on_database!(ClickhouseOldest, clickhouse_oldest, [$($test),*]);

        const TESTS: &[&str] = &[$(stringify!($test)),*];
    };
}

macro_rules! on_database {
    ($on:ident, $module:ident, [$($test:ident),*]) => {
        mod $module {
            $(
                #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
                async fn $test() {
                    if super::left_out(super::On::$on.kind(), stringify!($test)) {
                        return;
                    }
                    let _turn = super::take_turn(super::On::$on, stringify!($test)).await;
                    let Some(db) = super::Db::open(super::On::$on, stringify!($test)).await else { return };
                    tokio::time::timeout(super::LIMIT, super::$test(&db))
                        .await
                        .unwrap_or_else(|_| panic!("{} took over {:?}", stringify!($test), super::LIMIT));
                    db.finish().await;
                }
            )*
        }
    };
}

every_database!(
    its_own_url_pasted_opens_it,
    lists_its_tables_and_views,
    a_partitioned_table_is_one_table_in_the_list,
    pages_come_in_key_order,
    filtered_and_sorted_pages,
    a_sort_either_way_is_read_from_its_index,
    every_row_is_shown_once_without_a_key,
    rows_almost_the_same_are_shown_once_without_a_key,
    any_type_is_sorted_without_a_key,
    a_table_without_a_key_keeps_its_rows_apart,
    a_column_called_rowid_is_only_a_column,
    a_full_text_filter_works_without_a_key,
    a_table_opens_in_few_trips_to_the_server,
    a_table_opens_whatever_its_name,
    a_view_too_big_to_count_shows_its_rows,
    a_view_slow_to_start_shows_its_columns,
    a_slow_first_page_leaves_the_count_exact,
    a_table_opened_leaves_no_time_limit_behind,
    a_view_that_can_t_be_read_says_why,
    counts_follow_the_rows,
    long_values_come_back_whole,
    null_and_empty_text_stay_apart,
    awkward_values_round_trip,
    awkward_names_work_everywhere,
    columns_the_database_works_out_are_in_the_grid,
    bytes_typed_in_a_cell_are_those_bytes,
    a_new_row_s_cell_cleared_is_left_to_the_database,
    structure_describes_columns_keys_indexes_and_foreign_keys,
    a_key_to_or_from_a_partitioned_table_is_listed_once,
    relations_show_both_ends_of_a_foreign_key,
    a_commit_lands_whole,
    a_failed_commit_changes_nothing,
    a_commit_the_connection_drops_out_of_is_in_doubt,
    an_import_the_connection_drops_out_of_says_what_may_be_left,
    an_import_cut_off_halfway_leaves_nothing,
    a_table_is_made_changed_and_deleted,
    a_schema_change_that_fails_keeps_what_it_can,
    a_column_with_no_default_is_made_not_null_and_back,
    a_renamed_column_or_index_keeps_all_it_was_given,
    a_name_let_go_of_is_taken_in_the_same_commit,
    a_name_taken_in_a_commit_that_fails_loses_nothing,
    what_s_added_without_a_name_is_named_apart,
    query_tabs_give_text_and_count_changes,
    each_result_of_a_procedure_keeps_its_own_columns,
    a_dump_s_version_comments_run_where_they_are_sql,
    sql_pasted_from_a_web_page_runs,
    prod_asks_before_a_write_in_a_version_comment,
    a_script_s_delimiter_lines_say_where_its_bodies_end,
    prod_asks_before_a_write_after_a_delimiter_line,
    prod_asks_before_what_was_prepared_or_loads_a_file,
    prod_asks_before_a_write_is_explained_by_running_it,
    prod_asks_about_all_but_what_is_known_to_change_nothing,
    the_lists_follow_what_a_query_tab_runs,
    a_query_tab_keeps_its_transaction,
    a_query_tab_keeps_to_its_schema_through_a_rollback,
    the_toolbar_follows_the_search_path_a_query_tab_sets,
    autocomplete_knows_a_table_named_with_its_schema,
    autocomplete_gives_a_name_its_own_query_s_table,
    autocomplete_knows_the_row_an_upsert_was_to_insert,
    autocomplete_knows_a_temporary_table_once_it_s_made,
    the_types_autocomplete_offers_are_taken,
    autocomplete_reads_the_values_a_column_can_have,
    a_check_is_read_as_the_database_takes_it,
    autocomplete_offers_what_the_definitions_say,
    autocomplete_offers_columns_before_a_from_and_the_database_s_functions,
    what_s_typed_before_the_lists_are_read_is_offered_once_they_are,
    the_functions_autocomplete_offers_are_there,
    a_column_two_tables_have_is_offered_as_the_database_takes_it,
    a_star_written_out_gives_the_same,
    a_star_and_a_from_are_filled_in_from_the_database,
    a_name_a_select_gives_is_offered_where_the_database_takes_it,
    every_table_s_columns_are_read_at_once,
    the_where_bar_offers_what_a_column_can_be,
    the_where_bar_offers_what_its_rows_have,
    every_word_the_bars_offer_is_sql_here,
    every_word_offered_right_after_a_table_is_sql_here,
    where_comes_right_after_a_table,
    no_function_the_bars_offer_is_of_many_rows,
    a_query_tab_s_path_is_told_only_when_it_moves,
    a_bad_statement_is_not_a_lost_connection,
    stop_ends_a_running_statement,
    a_stop_before_or_after_touches_nothing_else,
    the_read_only_side_refuses_every_write,
    an_export_refuses_what_only_changes_a_setting,
    filters_refuse_what_isnt_one_condition,
    filters_run_read_only,
    a_filter_calling_a_function_that_writes_changes_nothing,
    the_schema_mark_follows_the_schema_not_the_rows,
    explain_plans_without_running_a_change,
    routines_and_sequences_are_listed,
    export_reads_a_table_whole_and_in_order,
    every_type_reads_as_text,
    every_type_exported_as_sql_loads_back_the_same,
    every_type_exported_as_csv_loads_back_the_same,
    numbers_are_exported_whole,
    a_table_exported_as_sql_loads_back_whole,
    rows_exported_as_sql_load_into_the_table_there,
    a_row_numbered_0_loads_back_as_0,
    dates_of_zeros_load_back,
    a_trigger_doesnt_run_over_the_rows_loaded,
    a_new_table_keeps_every_number_of_a_file,
    bytes_in_a_file_find_the_rows_that_have_them,
    a_filter_naming_a_value_no_row_has_is_told,
    a_json_value_finds_the_rows_that_have_it,
    the_ai_is_told_the_schema_and_never_a_row,
);

// ---------------------------------------------------------------- listing and reading

async fn lists_its_tables_and_views(db: &Db) {
    db.people(3).await;
    let view = format!("CREATE VIEW {} AS SELECT id, name FROM {}", db.q("people_names"), db.q("people"));
    db.exec(&view).await;
    let mut own: Vec<(String, bool)> =
        db.own_tables().await.into_iter().map(|t| (t.table.name, t.table.is_view)).collect();
    own.sort();
    assert_eq!(own, [(db.t("people"), false), (db.t("people_names"), true)], "{:?}", db.kind);
    for info in db.own_tables().await {
        // In the default schema, a table is listed by its own name.
        assert_eq!(info.label, info.table.name, "{:?}", db.kind);
    }
}

/// A table in partitions is one row of the list, whether its partitions are tables of their own,
/// as PostgreSQL's are, or not: those are under it, folded, and each opens as any table does.
/// They were all rows like any other (ISSUES-OTHERS.md, 25).
async fn a_partitioned_table_is_one_table_in_the_list(db: &Db) {
    use egui::Event;
    use egui::accesskit::Role;
    use egui_kittest::kittest::{NodeT, Queryable};
    let parted = match db.kind {
        Kind::Postgres => " PARTITION BY RANGE (id)",
        Kind::Mysql | Kind::Mariadb => " PARTITION BY HASH (id) PARTITIONS 3",
        Kind::Clickhouse => " PARTITION BY id % 3",
        Kind::Sqlite | Kind::Duckdb => "",
    };
    let visits = db.q("visits");
    db.exec(&format!("CREATE TABLE {visits} (id INTEGER PRIMARY KEY, page VARCHAR(20)){parted}")).await;
    let own_tables = db.kind == Kind::Postgres;
    if own_tables {
        let (b, plain) = (db.q("visits_b"), db.q("visits_old"));
        let part = |name: &str, of: &str, from: u32, to: u32, more: &str| {
            format!("CREATE TABLE {} PARTITION OF {of} FOR VALUES FROM ({from}) TO ({to}){more}", db.q(name))
        };
        db.exec(&part("visits_a", &visits, 1, 4, "")).await;
        db.exec(&part("visits_b", &visits, 4, 9, " PARTITION BY RANGE (id)")).await;
        db.exec(&part("visits_b_late", &b, 6, 9, "")).await;
        db.exec(&part("visits_b_early", &b, 4, 6, "")).await;
        // A table that takes another's columns isn't a partition of it.
        db.exec(&format!("CREATE TABLE {plain} (id INTEGER, page VARCHAR(20))")).await;
        db.exec(&format!("CREATE TABLE {} () INHERITS ({plain})", db.q("visits_older"))).await;
    }
    let rows: Vec<String> = (1..=8).map(|i| format!("({i}, 'page {i}')")).collect();
    db.exec(&format!("INSERT INTO {visits} VALUES {}", rows.join(", "))).await;

    let mut listed: Vec<(String, Option<String>)> =
        db.own_tables().await.into_iter().map(|t| (t.table.name, t.partition_of.map(|of| of.name))).collect();
    listed.sort();
    let table = |name: &str, of: Option<&str>| (db.t(name), of.map(|of| db.t(of)));
    let mut expected = vec![table("visits", None)];
    if own_tables {
        expected.extend([
            table("visits_a", Some("visits")),
            table("visits_b", Some("visits")),
            table("visits_b_early", Some("visits_b")),
            table("visits_b_late", Some("visits_b")),
            table("visits_old", None),
            table("visits_older", None),
        ]);
    }
    assert_eq!(listed, expected, "{:?}", db.kind);

    let (kind, prefix) = (db.kind, db.prefix.clone());
    let t = {
        let prefix = prefix.clone();
        move |name: &str| format!("{prefix}{name}")
    };
    in_a_window(db, move |app| {
        let filter = |app: &mut common::WorkspaceApp, text: String| {
            app.get_by_label("Filter tables and views").focus();
            app.run_ok();
            app.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
            app.event(Event::Text(text));
            app.run_ok();
        };
        // The rows, in order, as they're read out.
        let rows = |app: &common::WorkspaceApp| -> Vec<String> {
            app.query_all_by_role(Role::ListBoxOption)
                .filter_map(|o| o.accesskit_node().label())
                .filter_map(|l| l.strip_prefix(&prefix).map(str::to_owned))
                .collect()
        };
        filter(app, prefix.clone());
        common::wait_until(app, "the table", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &t("visits")).is_some()
        });
        let opens = |app: &mut common::WorkspaceApp, name: &str, count: u32| {
            common::double_click(app, Role::ListBoxOption, &t(name));
            common::wait_until(app, &format!("{kind:?}: {name}'s {count} rows"), |a| {
                a.query_by_role_and_label(Role::Grid, &t(name)).is_some()
                    && a.query_by_label_contains(&format!("table · {count} rows")).is_some()
            });
        };
        let arrow = |name: &str| format!("Partitions of {}", t(name));
        if !own_tables {
            assert_eq!(rows(app), ["visits"], "{kind:?}");
            assert!(app.query_by_role_and_label(Role::Button, &arrow("visits")).is_none(), "{kind:?}");
            opens(app, "visits", 8);
            return;
        }
        let folded = ["visits", "visits_old", "visits_older"];
        assert_eq!(rows(app), folded);
        let (_, _, note) = common::painted(app).into_iter().find(|(t, ..)| t == "2 partitions").unwrap();
        let row = app.get_by_role_and_label(Role::ListBoxOption, &t("visits")).rect();
        assert!(row.contains_rect(note), "how many it's in, on its row: {note:?} {row:?}");
        // The arrow lists them and opens nothing; so does the next one in.
        app.get_by_role_and_label(Role::Button, &arrow("visits")).click();
        app.run_ok();
        assert_eq!(rows(app), ["visits", "visits_a", "visits_b", "visits_old", "visits_older"]);
        app.get_by_role_and_label(Role::Button, &arrow("visits_b")).click();
        app.run_ok();
        let open = [
            "visits",
            "visits_a",
            "visits_b",
            "visits_b_early",
            "visits_b_late",
            "visits_old",
            "visits_older",
        ];
        assert_eq!(rows(app), open);
        assert!(app.query_by_role_and_label(Role::Grid, &t("visits")).is_none());
        let left = |app: &common::WorkspaceApp, name: &str| {
            common::painted(app).into_iter().find(|(text, ..)| *text == t(name)).unwrap().2.left()
        };
        assert!(
            left(app, "visits") < left(app, "visits_a") && left(app, "visits_b") < left(app, "visits_b_late")
        );
        // The table opens with every row, a partition with its own.
        opens(app, "visits", 8);
        opens(app, "visits_a", 3);
        opens(app, "visits_b", 5);
        opens(app, "visits_b_early", 2);
        app.get_by_role_and_label(Role::Button, &arrow("visits")).click();
        app.run_ok();
        assert_eq!(rows(app), folded);
        // Text only a partition has brings it up under what it's in, folded or not.
        filter(app, t("visits_b_l"));
        assert_eq!(rows(app), ["visits", "visits_b", "visits_b_late"]);
        opens(app, "visits_b_late", 3);
    })
    .await;
}

/// A column the database works out from the others is in its place among them, with its values,
/// marked so that nothing is written to it, and can be sorted and filtered by (ISSUES-OTHERS.md, 2).
async fn columns_the_database_works_out_are_in_the_grid(db: &Db) {
    for way in numbered(db) {
        numbered_table(db, &way, 3).await;
        let info = db.table("made").await;
        let shape = db.shape(&info).await;
        let columns: Vec<(&str, bool)> =
            shape.columns.iter().map(|c| (c.name.as_str(), c.generated)).collect();
        assert_eq!(
            columns,
            [("id", false), ("qty", false), ("twice", true), ("note", false)],
            "{:?}: {way:?}",
            db.kind
        );
        let reader = db.session.read_only();
        let twice = db.c("twice");
        let view = RowsView { filter: format!("{twice} > 2"), order: format!("{twice} DESC") };
        let page = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 10, None).await;
        let page = page.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
        assert_eq!(column(&texts(&page), 2), some(&["6", "4"]), "{:?}: {way:?}", db.kind);
        reader.close().await;
        let found = structure::structure(&db.session, &info.table).await.unwrap();
        assert_eq!(found.columns[2].automatic, Some("generated"), "{:?}: {way:?}", db.kind);
        unmake(db, way.0.is_some()).await;
    }
}

async fn pages_come_in_key_order(db: &Db) {
    let info = db.people(25).await;
    let shape = db.shape(&info).await;
    let names: Vec<&str> = shape.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "name", "score", "note"], "{:?}", db.kind);
    assert_eq!((shape.rows, shape.rows_exact), (25, true), "{:?}", db.kind);
    assert_eq!(shape.key.len(), db.key_parts(), "{:?}: the key is the id", db.kind);
    // SQLite's say, last, which of their values are bytes.
    let says_bytes = usize::from(db.kind == Kind::Sqlite);
    let page = |offset, limit| {
        let (info, shape) = (&info, &shape);
        async move {
            let rows = browse::page(&db.session, &info.table, shape, offset, limit, None).await.unwrap();
            for row in &rows {
                let width = shape.columns.len() + shape.key.len() + says_bytes;
                assert_eq!(row.len(), width, "{:?}", db.kind);
            }
            column(&texts(&rows), 0)
        }
    };
    let ids = |r: std::ops::RangeInclusive<u32>| r.map(|i| Some(i.to_string())).collect::<Vec<_>>();
    assert_eq!(page(0, 10).await, ids(1..=10), "{:?}", db.kind);
    assert_eq!(page(10, 10).await, ids(11..=20), "{:?}", db.kind);
    assert_eq!(page(20, 10).await, ids(21..=25), "{:?}", db.kind);
    assert!(page(30, 10).await.is_empty(), "{:?}", db.kind);
}

async fn filtered_and_sorted_pages(db: &Db) {
    let info = db.people(25).await;
    let shape = db.shape(&info).await;
    let reader = db.session.read_only();
    let view = RowsView { filter: "score > 30".into(), order: "name DESC".into() };
    let rows = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 100, None)
        .await
        .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    assert_eq!(column(&texts(&rows), col(&shape, "name")), some(&["p25", "p24", "p23", "p22", "p21"]));
    let stop = Stop::new();
    let counted = browse::count_rows(&reader, &info.table, "score > 30", &stop).await.unwrap();
    assert_eq!(counted, Some(5), "{:?}", db.kind);
    assert_eq!(browse::recount_filtered(&reader, &info.table, "score > 30").await.unwrap(), Some(5));
    // Past the end, and nothing matching.
    let rows = browse::filtered_page(&reader, &info.table, &shape, &view, 5, 100, None).await.unwrap();
    assert!(rows.is_empty(), "{:?}", db.kind);
    let none = RowsView { filter: "name = 'nobody'".into(), order: String::new() };
    let rows = browse::filtered_page(&reader, &info.table, &shape, &none, 0, 100, None).await.unwrap();
    assert!(rows.is_empty(), "{:?}", db.kind);
    reader.close().await;
}

/// A sort takes the rows as an index has them, whichever way either goes, and still shows every
/// row once. From high to low, MySQL and SQLite sorted the whole table for each page, as the
/// key went the other way (ISSUES-OTHERS.md, 15).
async fn a_sort_either_way_is_read_from_its_index(db: &Db) {
    let t = db.q("ranked");
    db.exec(&format!(
        "CREATE TABLE {t} (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, c INTEGER, d INTEGER, e INTEGER, \
         f INTEGER, g INTEGER, pad VARCHAR(80)){}",
        db.kind.table_options()
    ))
    .await;
    // Many rows tie in each column. Much smaller, and MySQL finds sorting them all cheaper.
    let rows: Vec<String> = (1..=6000)
        .map(|i| {
            let n = i * 7 % 40;
            format!("({i}, {n}, {n}, {}, {n}, {n}, {}, {n}, '{}')", i % 3, i % 5, "x".repeat(60))
        })
        .collect();
    db.exec(&format!("INSERT INTO {t} VALUES {}", rows.join(", "))).await;
    for (n, columns) in ["a", "b DESC", "c, d DESC", "e DESC, id DESC", "f, g DESC"].iter().enumerate() {
        db.index("", &format!("ranked_{n}"), &t, columns).await;
    }
    // How a plan says it sorts the rows itself, and what asks for one.
    let (explain, sorts) = match db.kind {
        Kind::Mysql | Kind::Mariadb => {
            db.rows(&format!("ANALYZE TABLE {t}")).await;
            ("EXPLAIN", Some("filesort"))
        }
        Kind::Sqlite => ("EXPLAIN QUERY PLAN", Some("TEMP B-TREE")),
        // Rows that tie are sorted among themselves, which takes no time worth it.
        Kind::Postgres => ("EXPLAIN", None),
        // It never sorts from an index.
        Kind::Duckdb => ("EXPLAIN", None),
        // Nor has one: a table is in its key's order, and in no other.
        Kind::Clickhouse => ("EXPLAIN PLAN", None),
    };
    let info = db.table("ranked").await;
    let shape = db.shape(&info).await;
    let reader = db.session.read_only();
    for (filter, order) in [
        ("", "id DESC"),
        ("", "a DESC"),
        ("", "a"),
        ("", "b DESC"),
        ("", "b"),
        ("c = 2", "d DESC"),
        ("c = 2", "d"),
        ("", "e DESC"),
        ("", "e"),
        ("", "f DESC, g"),
        ("", "f, g DESC"),
    ] {
        let view = RowsView { filter: filter.into(), order: order.into() };
        let sql = browse::page_sql(db.d(), &info.table, &shape, &view);
        let sql = sql
            .replace("LIMIT ? OFFSET ?", "LIMIT 10 OFFSET 0")
            .replace("LIMIT $1 OFFSET $2", "LIMIT 10 OFFSET 0")
            .replace("LIMIT {p1:UInt64} OFFSET {p2:UInt64}", "LIMIT 10 OFFSET 0");
        let plan = db.rows(&format!("{explain} {sql}")).await;
        // An index with one column backwards came with MariaDB 10.8.
        let mixed = order.contains(',') && db.mariadb_before([10, 8]);
        if let Some(sorts) = sorts.filter(|_| !mixed) {
            assert!(
                !format!("{plan:?}").contains(sorts),
                "{:?}: {filter} {order}\n{sql}\n{plan:#?}",
                db.kind
            );
        }
        // Page by page, every row once, in the order asked for.
        let mut read = Vec::new();
        for page in 0..3 {
            let rows =
                browse::filtered_page(&reader, &info.table, &shape, &view, page * 2100, 2100, None).await;
            read.extend(texts(&rows.unwrap_or_else(|f| panic!("{:?}: {order}: {f:?}", db.kind))));
        }
        let mut ids: Vec<u32> = column(&read, 0).into_iter().map(|id| id.unwrap().parse().unwrap()).collect();
        ids.sort_unstable();
        let wanted: Vec<u32> = (1..=6000).filter(|i| filter.is_empty() || i % 3 == 2).collect();
        assert_eq!(ids, wanted, "{:?}: {filter} {order}", db.kind);
        let (by, falls) = match order.split_once(' ') {
            Some((name, way)) => (name, way.starts_with("DESC")),
            None => (order.split(',').next().unwrap(), false),
        };
        let sorted: Vec<i64> = column(&read, col(&shape, by.trim_end_matches(',')))
            .into_iter()
            .map(|v| v.unwrap().parse().unwrap())
            .collect();
        assert!(
            sorted.is_sorted_by(|a, b| if falls { a >= b } else { a <= b }),
            "{:?}: {filter} {order}",
            db.kind
        );
    }
    reader.close().await;
}

/// The rows of the pages at `offsets`, 1,000 to a page, as they come when they're scrolled to.
async fn pages_at(
    db: &Db,
    reader: &db::ReadOnly,
    info: &TableInfo,
    shape: &browse::Shape,
    view: &RowsView,
    offsets: &[u64],
) -> Vec<Vec<Option<String>>> {
    let mut read = Vec::new();
    for offset in offsets {
        let rows = if view.filter.is_empty() && view.order.is_empty() {
            browse::page(&db.session, &info.table, shape, *offset, 1000, None).await
        } else {
            browse::filtered_page(reader, &info.table, shape, view, *offset, 1000, None).await
        };
        read.extend(texts(&rows.unwrap_or_else(|f| panic!("{:?}: {view:?}: {f:?}", db.kind))));
    }
    read
}

/// Without a primary key a page came in whatever order the server had for it, another for each
/// page: a row was shown twice, and one never (ISSUES-OTHERS.md, section 5). On PostgreSQL
/// even with no sort, once a table is over a quarter of its memory, as this one is.
async fn every_row_is_shown_once_without_a_key(db: &Db) {
    let (ten, t) = (db.q("ten"), db.q("loose"));
    db.exec(&format!("CREATE TABLE {ten} (i INTEGER)")).await;
    db.exec(&format!("INSERT INTO {ten} VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8), (9)")).await;
    db.exec(&format!(
        "CREATE TABLE {t} (n INTEGER, age INTEGER, status VARCHAR(10), pad VARCHAR(2000)){}",
        db.kind.table_options()
    ))
    .await;
    let wide = match db.kind {
        // Its memory for tables is 128 MB as it comes.
        Kind::Postgres => 1900,
        // Rows this wide it reads by an index for the first pages, and sorts for those further on.
        Kind::Mysql => 1000,
        Kind::Sqlite | Kind::Mariadb | Kind::Duckdb | Kind::Clickhouse => 100,
    };
    let n = "a.i * 10000 + b.i * 1000 + c.i * 100 + d.i * 10 + e.i";
    db.exec(&format!(
        "INSERT INTO {t} SELECT {n}, ({n}) * 7 % 90, CASE ({n}) % 3 WHEN 0 THEN 'new' WHEN 1 THEN 'paid' \
         ELSE 'sent' END, '{}' FROM {ten} a, {ten} b, {ten} c, {ten} d, {ten} e WHERE a.i < 2",
        "x".repeat(wide)
    ))
    .await;
    db.index("", "loose_age", &t, "age").await;
    db.exec(&format!("CREATE VIEW {} AS SELECT * FROM {t}", db.q("loose_view"))).await;
    match db.kind {
        Kind::Postgres | Kind::Duckdb | Kind::Sqlite => db.exec("ANALYZE").await,
        Kind::Mysql | Kind::Mariadb => drop(db.rows(&format!("ANALYZE TABLE {t}")).await),
        Kind::Clickhouse => {}
    }
    let reader = db.session.read_only();
    let mut wrong = Vec::new();
    for name in ["loose", "loose_view"] {
        let info = db.table(name).await;
        let shape = db.shape(&info).await;
        assert_eq!((shape.rows, shape.rows_exact), (20_000, true), "{:?}: {name}", db.kind);
        // The page a table opens with, and one exported, are the ones scrolled to.
        let shown = pages_at(db, &reader, &info, &shape, &RowsView::default(), &[0, 3000]).await;
        let (_, first) = browse::open(&db.session, &info.table, None, Some(1000)).await.unwrap();
        if let Some(first) = first {
            assert!(texts(&first) == shown[..1000], "{:?}: {name} opened with other rows", db.kind);
        }
        let mut out: Texts = Vec::new();
        let page = export::Rows::Table {
            table: info.table.clone(),
            shape: shape.clone(),
            view: RowsView::default(),
            offset: 3000,
            limit: Some(1000),
        };
        let each = |row| {
            out.push(exported(row));
            Ok(())
        };
        export::read(&reader, &page, &Stop::new(), each).await.unwrap();
        assert!(
            column(&out, 0) == column(&shown[1000..].to_vec(), 0),
            "{:?}: {name} exported others",
            db.kind
        );
        for (filter, order) in [
            ("", ""),
            ("age > 20", ""),
            ("", "status"),
            ("", "status DESC"),
            ("", "age"),
            ("age > 20", "status, age DESC"),
        ] {
            // A view's rows have no place of their own to come in unsorted, and MariaDB takes
            // another index to its pages further on.
            if (name, filter, order, db.kind) == ("loose_view", "age > 20", "", Kind::Mariadb) {
                continue;
            }
            let view = RowsView { filter: filter.into(), order: order.into() };
            let offsets = [0, 1000, 2000, 3000, 8000, 9000, 13_000, 14_000];
            let rows = pages_at(db, &reader, &info, &shape, &view, &offsets).await;
            assert_eq!(rows.len(), 8000, "{:?}: {name}, {view:?}", db.kind);
            let mut seen: Vec<_> = column(&rows, 0);
            seen.sort();
            seen.dedup();
            if seen.len() != rows.len() {
                wrong.push(format!("{name}, {filter:?} by {order:?}: {} of {}", seen.len(), rows.len()));
            }
        }
    }
    reader.close().await;
    assert!(wrong.is_empty(), "{:?}: different rows\n{}", db.kind, wrong.join("\n"));
}

/// Rows with nothing else to tell them apart are ordered by all they hold, exactly: a text
/// column's own order can have `a` and `A` tie, and MySQL's does.
async fn rows_almost_the_same_are_shown_once_without_a_key(db: &Db) {
    let t = db.q("near");
    let either_case = match db.kind {
        Kind::Sqlite | Kind::Duckdb => " COLLATE NOCASE",
        Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => "",
    };
    let options = db.kind.table_options();
    db.exec(&format!("CREATE TABLE {t} (one INTEGER, word VARCHAR(20){either_case}){options}")).await;
    // One word, in every way its letters can be small and capital.
    let words: Vec<String> = (0..1024u32)
        .map(|i| (0..10).map(|bit| if ((i * 389 % 1024) >> bit) & 1 == 1 { 'A' } else { 'a' }).collect())
        .collect();
    let rows: Vec<String> = words.iter().map(|word| format!("(1, '{word}')")).collect();
    db.exec(&format!("INSERT INTO {t} VALUES {}", rows.join(", "))).await;
    db.exec(&format!("CREATE VIEW {} AS SELECT * FROM {t}", db.q("near_view"))).await;
    let mut words: Vec<Option<String>> = words.into_iter().map(Some).collect();
    words.sort();
    let reader = db.session.read_only();
    for name in ["near", "near_view"] {
        let info = db.table(name).await;
        let shape = db.shape(&info).await;
        for order in ["one", "word DESC", "one, word"] {
            let view = RowsView { filter: "one = 1".into(), order: order.into() };
            let mut read = Vec::new();
            for page in 0..11 {
                let rows =
                    browse::filtered_page(&reader, &info.table, &shape, &view, page * 100, 100, None).await;
                read.extend(texts(&rows.unwrap_or_else(|f| panic!("{:?}: {order}: {f:?}", db.kind))));
            }
            let mut read = column(&read, 1);
            read.sort();
            assert!(read == words, "{:?}: {name} by {order}: not every row once", db.kind);
        }
    }
    reader.close().await;
}

/// Some types can't be sorted by, and a table without a key, or a view, may have any.
async fn any_type_is_sorted_without_a_key(db: &Db) {
    db.as_declared().await;
    let cases = cases(db);
    let options = db.kind.table_options();
    let defs: Vec<String> = cases
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{} {}{}", db.c(&format!("c{i}")), c.type_name, db.null()))
        .collect();
    db.exec(&format!("CREATE TABLE {} (n INTEGER, {}){options}", db.q("any"), defs.join(", "))).await;
    let values: Vec<&str> = cases.iter().map(|c| c.literal).collect();
    let nulls = vec!["NULL"; cases.len()].join(", ");
    let full = values.join(", ");
    db.exec(&format!("INSERT INTO {} VALUES (2, {full}), (1, {full}), (NULL, {nulls})", db.q("any"))).await;
    db.exec(&format!("CREATE VIEW {} AS SELECT * FROM {}", db.q("any_view"), db.q("any"))).await;
    let reader = db.session.read_only();
    for name in ["any", "any_view"] {
        let info = db.table(name).await;
        let shape = db.shape(&info).await;
        for (filter, order, expected) in
            [("", "n DESC", 3), ("n > 0", "n", 2), ("n > 0", "", 2), ("n > 0", "c0", 2), ("", "c0", 3)]
        {
            let view = RowsView { filter: filter.into(), order: order.into() };
            let rows = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 10, None)
                .await
                .unwrap_or_else(|f| panic!("{:?}: {name}, {view:?}: {f:?}", db.kind));
            assert_eq!(rows.len(), expected, "{:?}: {name}, {view:?}", db.kind);
        }
    }
    reader.close().await;
}

/// What sets a table's rows apart when it has no key: the database's own address of a row, or
/// on MySQL and MariaDB, which have none, a unique index's columns that are never NULL.
async fn a_table_without_a_key_keeps_its_rows_apart(db: &Db) {
    let t = db.q("coded");
    db.exec(&format!(
        "CREATE TABLE {t} (code VARCHAR(20) NOT NULL, place INTEGER NOT NULL, maybe INTEGER){}",
        db.kind.table_options()
    ))
    .await;
    db.exec(&format!("INSERT INTO {t} VALUES ('b', 1, NULL), ('a', 1, NULL), ('a', 2, 3)")).await;
    db.exec(&format!("CREATE VIEW {} AS SELECT * FROM {t}", db.q("coded_view"))).await;
    let apart = async |name: &str| {
        let shape = db.shape(&db.table(name).await).await;
        let own = matches!(db.kind, Kind::Sqlite | Kind::Clickhouse);
        assert_eq!(shape.key.is_empty(), name != "coded" || !own, "{:?}", db.kind);
        // None of it is a key to edit by.
        let edited = !shape.key.is_empty();
        assert_eq!(shape.read_only.is_none(), edited, "{:?}: {name}", db.kind);
        shape.apart
    };
    let (none, both): (&[&str], &[&str]) = (&[], &["place", "code"]);
    let always = match db.kind {
        Kind::Postgres => &["tableoid", "ctid"][..],
        Kind::Duckdb => &["rowid"],
        // Its key.
        Kind::Sqlite | Kind::Clickhouse => none,
        Kind::Mysql | Kind::Mariadb => none,
    };
    let servers_own = !matches!(db.kind, Kind::Mysql | Kind::Mariadb);
    assert_eq!(apart("coded").await, always, "{:?}", db.kind);
    assert_eq!(apart("coded_view").await, none, "{:?}: a view", db.kind);
    // Many rows can have NULL in one, and one that isn't unique tells nothing.
    db.index("UNIQUE ", "coded_a", &t, "maybe").await;
    db.index("UNIQUE ", "coded_b", &t, "place, code, maybe").await;
    db.index("", "coded_c", &t, "place").await;
    assert_eq!(apart("coded").await, always, "{:?}: no index that tells them apart", db.kind);
    db.index("UNIQUE ", "coded_d", &t, "place, code").await;
    assert_eq!(apart("coded").await, if servers_own { always } else { both }, "{:?}", db.kind);
    // It's read by that, filtered or sorted.
    let info = db.table("coded").await;
    let shape = db.shape(&info).await;
    let reader = db.session.read_only();
    for order in ["place", "place DESC", "maybe", ""] {
        let view = RowsView { filter: "place < 9".into(), order: order.into() };
        let mut read = Vec::new();
        for page in 0..3 {
            let rows = browse::filtered_page(&reader, &info.table, &shape, &view, page, 1, None).await;
            read.extend(texts(&rows.unwrap_or_else(|f| panic!("{:?}: {order}: {f:?}", db.kind))));
        }
        let mut read: Vec<_> = read.into_iter().map(|row| (row[0].clone(), row[1].clone())).collect();
        read.sort();
        read.dedup();
        assert_eq!(read.len(), 3, "{:?}: {order}", db.kind);
    }
    reader.close().await;
}

/// SQLite's and DuckDB's address of a row is `rowid`, but a column can be called that, and then
/// it's the column's: an edit was refused, as it was for every row with the same in it.
async fn a_column_called_rowid_is_only_a_column(db: &Db) {
    let t = db.q("rowed");
    db.exec(&format!("CREATE TABLE {t} (RowId INTEGER, name VARCHAR(10)){}", db.kind.table_options())).await;
    db.exec(&format!("INSERT INTO {t} VALUES (7, 'a'), (7, 'b'), (7, 'c')")).await;
    let info = db.table("rowed").await;
    let shape = db.shape(&info).await;
    let reader = db.session.read_only();
    let view = RowsView { filter: String::new(), order: "RowId".into() };
    let mut names = Vec::new();
    for page in 0..3 {
        let rows = browse::filtered_page(&reader, &info.table, &shape, &view, page, 1, None).await.unwrap();
        names.extend(column(&texts(&rows), 1));
    }
    reader.close().await;
    names.sort();
    assert_eq!(names, some(&["a", "b", "c"]), "{:?}", db.kind);
    match db.kind {
        // Those that edit a table without a key of its own.
        Kind::Sqlite | Kind::Clickhouse => {
            let rows = browse::page(&db.session, &info.table, &shape, 0, 10, None).await.unwrap();
            let key = shape.row_key(db.d(), &rows[1]).unwrap();
            let mut changes = ChangeSet::default();
            changes.stage(&info, &shape, key, 1, Some("b".into()), Some("B".into()));
            db.commit(&changes).await;
            let names = db.rows(&format!("SELECT name FROM {t} ORDER BY lower(name)")).await;
            assert_eq!(column(&names, 0), some(&["a", "B", "c"]), "{:?}", db.kind);
        }
        Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Duckdb => {
            assert!(shape.read_only.is_some(), "{:?}", db.kind);
        }
    }
}

/// MySQL and MariaDB are told to read a filtered table without its indexes, to keep its rows in
/// one order, and refuse some searches of text without theirs.
async fn a_full_text_filter_works_without_a_key(db: &Db) {
    match db.kind {
        Kind::Mysql | Kind::Mariadb => {}
        // Their searches of text need no index.
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => return,
    }
    let t = db.q("said");
    db.exec(&format!(
        "CREATE TABLE {t} (n INTEGER, words TEXT, FULLTEXT (words)){}",
        db.kind.table_options()
    ))
    .await;
    db.exec(&format!("INSERT INTO {t} VALUES (1, 'something said'), (2, 'nothing'), (3, 'said again')"))
        .await;
    let info = db.table("said").await;
    let shape = db.shape(&info).await;
    let reader = db.session.read_only();
    for (how, order) in [("", ""), (" IN BOOLEAN MODE", ""), (" in boolean mode", "n")] {
        let view = RowsView { filter: format!("Match (words) AGAINST ('+said'{how})"), order: order.into() };
        let rows = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 10, None)
            .await
            .unwrap_or_else(|f| panic!("{:?}: {view:?}: {f:?}", db.kind));
        let mut found = column(&texts(&rows), 0);
        found.sort();
        assert_eq!(found, some(&["1", "3"]), "{:?}: {view:?}", db.kind);
    }
    reader.close().await;
}

/// Each trip to a server far away is a wait: 100 ms and more. Opening a table took 16 one after
/// another before its rows, and some 55 in all (until 27 Dec 2026; ISSUES-OTHERS.md, 16).
async fn a_table_opens_in_few_trips_to_the_server(db: &Db) {
    use egui::Role;
    use egui_kittest::kittest::Queryable;
    match db.kind {
        Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => {}
        // No server: a file on this computer.
        Kind::Sqlite | Kind::Duckdb => return,
    }
    db.people(25).await;
    db.exec(&format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, person INTEGER, FOREIGN KEY (person) REFERENCES {} (id))",
        db.q("visits"),
        db.q("people")
    ))
    .await;
    db.exec(&format!("INSERT INTO {} VALUES (1, 1), (2, 5)", db.q("visits"))).await;
    let server = common::Trips::to(&db.config.server.host, db.config.server.port);
    let (mut config, password, kind) = (db.config.clone(), db.password.clone(), db.kind);
    (config.server.host, config.server.port) = ("127.0.0.1".into(), server.port);
    db.exec(&format!("CREATE TABLE {} AS SELECT * FROM {}", db.q("unkeyed"), db.q("people"))).await;
    let (prefix, tables) = (db.prefix.clone(), [db.t("people"), db.t("visits"), db.t("unkeyed")]);
    let done = tokio::task::spawn_blocking(move || {
        let size = egui::vec2(1500.0, 800.0);
        let app = &mut common::workspace_with(config, password, egui::Theme::Light, 1.0, size);
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(egui::Event::Text(prefix));
        for table in tables {
            common::wait_until(app, "the table", |a| {
                a.query_by_role_and_label(Role::ListBoxOption, &table).is_some()
            });
            server.settle(app);
            let before = server.count();
            common::double_click(app, Role::ListBoxOption, &table);
            common::wait_until(app, "its rows", |a| {
                a.query_by_role_and_label(Role::Grid, &table).is_some() && a.state().stats().cache.rows > 0
            });
            // Its structure's answer comes in parts, and a busy server's last can be long after its
            // first: the check as it's handed back then counted as the next table's.
            common::wait_for_structure(app);
            server.settle(app);
            let after = server.count();
            // Its rows: whether the connection's there, its columns and key, then the first page
            // and the count. Its structure, meanwhile on another: whether it's there, and the
            // rest. Then whether each is still there, handed back.
            let trips = after.trips - before.trips;
            let asked = after.asked(&before);
            if kind == Kind::Clickhouse {
                // Each is a request of its own, but they go in two waves, most of them at once: its
                // columns, what it's sorted by and whether its rows have an address, with its
                // structure and the views that read it, and then the rows and their count. A
                // materialized view's take one more, and so does the first table's: how long a
                // deleted one can be brought back for, which is the same for all of them.
                let most = if table.ends_with("people") { 10 } else { 9 };
                assert!(trips <= most, "{kind:?}: {table} took {trips} trips:{asked}");
                assert!(after.longest(&before) <= 3, "{kind:?}: {table}, one after another:{asked}");
                continue;
            }
            assert!(trips <= 7, "{kind:?}: {table} took {trips} trips:{asked}");
            assert_eq!(after.connections, before.connections, "{kind:?}: {table} opened a connection");
            assert_eq!(after.longest(&before), 4, "{kind:?}: {table}, one after another:{asked}");
        }
    });
    if let Err(e) = done.await {
        std::panic::resume_unwind(e.into_panic());
    }
}

/// Its name is written in what's asked as a table opens, not sent apart from it.
async fn a_table_opens_whatever_its_name(db: &Db) {
    for name in ["it's", r"back\slash", r"both\'s; SELECT 1; --", "a $1 and a ?", "\"quoted\" `twice`"] {
        let table = db.t(name);
        let quoted = db.d().quote(&table);
        db.exec(&format!("CREATE TABLE {quoted} (id INTEGER PRIMARY KEY, name VARCHAR(20))")).await;
        db.exec(&format!("INSERT INTO {quoted} VALUES (1, 'a'), (2, 'b')")).await;
        let info = db.table(name).await;
        let (shape, first) = browse::open(&db.session, &info.table, None, Some(1)).await.unwrap();
        let columns: Vec<&str> = shape.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(columns, ["id", "name"], "{:?}: {name}", db.kind);
        assert_eq!(shape.key.len(), db.key_parts(), "{:?}: {name}", db.kind);
        assert_eq!((shape.rows, shape.rows_exact), (2, true), "{:?}: {name}", db.kind);
        // As they come when they're asked for after.
        let page = browse::page(&db.session, &info.table, &shape, 0, 1, None).await.unwrap();
        match db.kind {
            Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => {
                assert_eq!(first, Some(page), "{:?}", db.kind);
            }
            Kind::Sqlite | Kind::Duckdb => assert_eq!(first, None, "{:?}", db.kind),
        }
        let structure = structure::structure(&db.session, &info.table).await.unwrap();
        assert_eq!(structure.columns.len(), 2, "{:?}: {name}", db.kind);
    }
}

/// A view of so many rows that none of these counts them all in the 3 s it's given.
async fn endless(db: &Db) -> String {
    db.people(2000).await;
    let people = db.q("people");
    format!(
        "FROM {people} a CROSS JOIN {people} b CROSS JOIN {people} c CROSS JOIN {people} d \
         WHERE a.id + b.id + c.id + d.id > 0"
    )
}

/// With no estimate to go by either, it was taken to have none, and none were asked for (until
/// 27 Dec 2026).
async fn a_view_too_big_to_count_shows_its_rows(db: &Db) {
    use egui::Role;
    use egui_kittest::kittest::Queryable;
    let from = endless(db).await;
    db.exec(&format!("CREATE VIEW {} AS SELECT a.id {from}", db.q("pairs"))).await;
    let (view, kind) = (db.t("pairs"), db.kind);
    in_a_window(db, move |app| {
        only_in_the_list(app, &view);
        common::wait_until(app, "the view", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &view).is_some()
        });
        common::double_click(app, Role::ListBoxOption, &view);
        common::wait_until(app, "its rows", |a| a.state().stats().cache.rows > 0);
        let stats = app.state().stats();
        assert!(stats.rows > stats.cache.rows as u64, "{kind:?}: there are more than {stats:?}");
    })
    .await;
}

/// Its first rows are given no longer than the count: what it's of shows meanwhile, and the
/// rows are waited for on their own.
async fn a_view_slow_to_start_shows_its_columns(db: &Db) {
    let from = endless(db).await;
    db.exec(&format!("CREATE VIEW {} AS SELECT count(*) AS n {from}", db.q("sums"))).await;
    let info = db.table("sums").await;
    let started = Instant::now();
    let (shape, first) = browse::open(&db.session, &info.table, None, Some(100)).await.unwrap();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(8), "{:?}: {took:?}", db.kind);
    assert_eq!(shape.columns.len(), 1, "{:?}", db.kind);
    assert_eq!((first, shape.rows_exact), (None, false), "{:?}", db.kind);
    // The server isn't still at it.
    let running = match db.kind {
        Kind::Postgres => {
            "SELECT count(*) FROM pg_stat_activity WHERE state = 'active' AND query LIKE '%{}%' \
             AND pid <> pg_backend_pid()"
        }
        Kind::Mysql | Kind::Mariadb => {
            "SELECT count(*) FROM information_schema.processlist WHERE info LIKE '%{}%' \
             AND id <> connection_id()"
        }
        Kind::Clickhouse => {
            "SELECT count() FROM system.processes WHERE query LIKE '%{}%' AND query_id <> queryID()"
        }
        Kind::Sqlite | Kind::Duckdb => return,
    };
    // It says it has stopped before it has cleared up after it.
    let until = Instant::now() + Duration::from_secs(5);
    while db.one(&running.replace("{}", &db.t("sums"))).await.as_deref() != Some("0") {
        assert!(Instant::now() < until, "{:?} is still at it", db.kind);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The count isn't given up on for the page's sake, which has a limit of its own.
async fn a_slow_first_page_leaves_the_count_exact(db: &Db) {
    let from = endless(db).await;
    let people = db.q("people");
    // What each does without to count the rows.
    let slow = match db.kind {
        Kind::Sqlite | Kind::Postgres | Kind::Mariadb => format!("(SELECT count(*) {from} AND a.id <> p.id)"),
        Kind::Mysql => "SLEEP(0.1)".to_owned(),
        Kind::Duckdb => "list_sum(range(10000000 + p.id))".to_owned(),
        Kind::Clickhouse => "sleepEachRow(0.02)".to_owned(),
    };
    db.exec(&format!("CREATE VIEW {} AS SELECT p.id, {slow} AS n FROM {people} p", db.q("sums"))).await;
    let info = db.table("sums").await;
    let started = Instant::now();
    let (shape, first) = browse::open(&db.session, &info.table, None, Some(100)).await.unwrap();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(3), "{:?}: {took:?}", db.kind);
    assert_eq!((first, shape.rows, shape.rows_exact), (None, 2000, true), "{:?}", db.kind);
}

/// What's given only so long is the page and the count a table opens with. MariaDB 10.3 went on to
/// stop anything else on that connection after 1 s, a commit too.
async fn a_table_opened_leaves_no_time_limit_behind(db: &Db) {
    let slow = match db.kind {
        Kind::Postgres => "pg_sleep(1.6)::text",
        Kind::Mysql | Kind::Mariadb => "SLEEP(1.6)",
        Kind::Clickhouse => "sleep(1.6)",
        // They're given no limit by the database.
        Kind::Sqlite | Kind::Duckdb => return,
    };
    let info = db.people(3).await;
    db.exec(&format!("CREATE VIEW {} AS SELECT 1 AS id, {slow} AS slept", db.q("sleeps"))).await;
    let sleeps = db.table("sleeps").await;
    let shape = db.shape(&info).await;
    // At once, for each to be on another connection.
    let open = || browse::open(&db.session, &info.table, None, Some(100));
    let opened = tokio::join!(open(), open(), open());
    for opened in [opened.0, opened.1, opened.2] {
        let (opened, first) = opened.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
        assert_eq!((opened.rows, first.map(|rows| rows.len())), (shape.rows, Some(3)), "{:?}", db.kind);
    }
    let columns = db.shape(&sleeps).await;
    let page = || browse::page(&db.session, &sleeps.table, &columns, 0, 10, None);
    let read = tokio::join!(page(), page(), page());
    for read in [read.0, read.1, read.2] {
        assert_eq!(read.map(|rows| rows.len()).unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind)), 1);
    }
}

/// Its columns and count still come, and the server's own words where its rows would be.
async fn a_view_that_can_t_be_read_says_why(db: &Db) {
    use egui::Role;
    use egui_kittest::kittest::Queryable;
    db.people(3).await;
    let people = db.q("people");
    let (value, why) = match db.kind {
        // It takes the first of the rows, where the others refuse more than one.
        Kind::Sqlite => ("json_extract('{', '$')".to_owned(), "malformed JSON"),
        Kind::Postgres | Kind::Duckdb => (format!("(SELECT id FROM {people})"), "ore than one row"),
        Kind::Mysql | Kind::Mariadb => (format!("(SELECT id FROM {people})"), "more than 1 row"),
        // It finds that out as the view's made.
        Kind::Clickhouse => ("throwIf(id > 0, 'it breaks')".to_owned(), "it breaks"),
    };
    db.exec(&format!("CREATE VIEW {} AS SELECT id, {value} AS broken FROM {people}", db.q("wrong"))).await;
    let (view, kind) = (db.t("wrong"), db.kind);
    in_a_window(db, move |app| {
        only_in_the_list(app, &view);
        common::wait_until(app, "the view", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &view).is_some()
        });
        common::double_click(app, Role::ListBoxOption, &view);
        common::wait_until(app, "why it can't be read", |a| {
            common::painted(a).iter().any(|(text, ..)| text.contains(why))
        });
        assert_eq!(app.state().stats().rows, 3, "{kind:?}");
    })
    .await;
}

async fn counts_follow_the_rows(db: &Db) {
    let info = db.people(25).await;
    assert_eq!(browse::recount(&db.session, &info.table).await.unwrap(), Some(25), "{:?}", db.kind);
    db.exec(&format!("INSERT INTO {} VALUES (26, 'p26', 1, NULL), (27, 'p27', 2, NULL)", db.q("people")))
        .await;
    assert_eq!(browse::recount(&db.session, &info.table).await.unwrap(), Some(27), "{:?}", db.kind);
    db.exec(&format!("DELETE FROM {} WHERE id > 0", db.q("people"))).await;
    assert_eq!(browse::recount(&db.session, &info.table).await.unwrap(), Some(0), "{:?}", db.kind);
    let shape = db.shape(&info).await;
    assert_eq!((shape.rows, shape.rows_exact), (0, true), "{:?}", db.kind);
}

async fn long_values_come_back_whole(db: &Db) {
    let ddl = format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, body {}){}",
        db.q("long"),
        db.kind.long_text(),
        db.kind.table_options()
    );
    db.exec(&ddl).await;
    let body: String = "0123456789".repeat(20_000);
    db.exec(&format!("INSERT INTO {} VALUES (1, {})", db.q("long"), db.text(&body))).await;
    let info = db.table("long").await;
    let shape = db.shape(&info).await;
    let rows = browse::page(&db.session, &info.table, &shape, 0, 10, None).await.unwrap();
    let key = shape.row_key(db.d(), &rows[0]).unwrap();
    let at = col(&shape, "body");
    let (length, whole) =
        browse::full_value(&db.session, &info.table, &shape, &key, at, 300_000).await.unwrap();
    assert_eq!(length, 200_000, "{:?}", db.kind);
    assert_eq!(whole.as_deref(), Some(body.as_str()), "{:?}: the value whole", db.kind);
    let (length, start) = browse::full_value(&db.session, &info.table, &shape, &key, at, 15).await.unwrap();
    assert_eq!((length, start.as_deref()), (200_000, Some("012345678901234")), "{:?}", db.kind);
    // A page and a query tab get the start of it, marked as cut: the whole value
    // is read only when it's opened.
    let shown = |value: Option<String>| {
        let value = value.unwrap_or_else(|| panic!("{:?}: no value", db.kind));
        assert!(
            browse::is_cut(&value),
            "{:?}: {} characters, not marked cut",
            db.kind,
            value.chars().count()
        );
        assert!(body.starts_with(&value[..browse::CELL_CHARS]), "{:?}: not the value's start", db.kind);
    };
    shown(texts(&rows)[0][at].clone());
    shown(db.one(&format!("SELECT body FROM {}", db.q("long"))).await);
}

async fn null_and_empty_text_stay_apart(db: &Db) {
    db.exec(&format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, a TEXT){}",
        db.q("blank"),
        db.kind.table_options()
    ))
    .await;
    db.exec(&format!("INSERT INTO {} VALUES (1, NULL), (2, ''), (3, ' ')", db.q("blank"))).await;
    let info = db.table("blank").await;
    let shape = db.shape(&info).await;
    let rows = texts(&browse::page(&db.session, &info.table, &shape, 0, 10, None).await.unwrap());
    let want = vec![None, Some(String::new()), Some(" ".to_owned())];
    assert_eq!(column(&rows, col(&shape, "a")), want, "{:?}: a page", db.kind);
    let queried = db.rows(&format!("SELECT a FROM {} ORDER BY id", db.q("blank"))).await;
    assert_eq!(column(&queried, 0), want, "{:?}: a query tab", db.kind);
    // A filter tells them apart too. MariaDB's collation ignores trailing spaces
    // when it compares, so ' ' equals '' there: the database's rule, not ours.
    let reader = db.session.read_only();
    let empty = RowsView { filter: "a = ''".into(), order: String::new() };
    let rows = browse::filtered_page(&reader, &info.table, &shape, &empty, 0, 10, None).await.unwrap();
    let want: &[&str] = if db.kind == Kind::Mariadb { &["2", "3"] } else { &["2"] };
    assert_eq!(column(&texts(&rows), 0), some(want), "{:?}", db.kind);
    let null = RowsView { filter: "a IS NULL".into(), order: String::new() };
    let rows = browse::filtered_page(&reader, &info.table, &shape, &null, 0, 10, None).await.unwrap();
    assert_eq!(column(&texts(&rows), 0), some(&["1"]), "{:?}", db.kind);
    reader.close().await;
}

/// Values that are easy to get wrong on the way in or out.
const AWKWARD: &[&str] = &[
    "it's",
    "back\\slash",
    "\\'both\\'",
    "\"double\"",
    "日本語 ✓ 😀",
    "émigré",
    "line\nbreak",
    "tab\there",
    "100% _under_",
    "  spaced  ",
    "--not a comment",
    "/* nor this */",
    "$$dollars$$",
];

async fn awkward_values_round_trip(db: &Db) {
    let ddl = format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, v TEXT){}",
        db.q("awkward"),
        db.kind.table_options()
    );
    db.exec(&ddl).await;
    for (i, value) in AWKWARD.iter().enumerate() {
        db.exec(&format!("INSERT INTO {} VALUES ({}, {})", db.q("awkward"), i + 1, db.text(value))).await;
    }
    let info = db.table("awkward").await;
    let shape = db.shape(&info).await;
    let rows = browse::page(&db.session, &info.table, &shape, 0, 100, None).await.unwrap();
    assert_eq!(column(&texts(&rows), col(&shape, "v")), some(AWKWARD), "{:?}: a page", db.kind);
    let queried = db.rows(&format!("SELECT v FROM {} ORDER BY id", db.q("awkward"))).await;
    assert_eq!(column(&queried, 0), some(AWKWARD), "{:?}: a query tab", db.kind);

    // Each goes back in through an edit, and comes out the same: the edits use
    // parameters, not literals.
    let mut changes = ChangeSet::default();
    let at = col(&shape, "v");
    for (i, row) in rows.iter().enumerate() {
        let value = AWKWARD[AWKWARD.len() - 1 - i];
        let key = shape.row_key(db.d(), row).unwrap();
        changes.stage(&info, &shape, key, at, Some(AWKWARD[i].into()), Some(value.into()));
    }
    db.commit(&changes).await;
    let reversed: Vec<&str> = AWKWARD.iter().rev().copied().collect();
    let queried = db.rows(&format!("SELECT v FROM {} ORDER BY id", db.q("awkward"))).await;
    assert_eq!(column(&queried, 0), some(&reversed), "{:?}: after the edits", db.kind);

    // And a filter finds each by its value.
    let reader = db.session.read_only();
    for value in AWKWARD {
        let view = RowsView { filter: format!("v = {}", db.text(value)), order: String::new() };
        let rows = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 10, None)
            .await
            .unwrap_or_else(|f| panic!("{:?}: {value:?}: {f:?}", db.kind));
        assert_eq!(rows.len(), 1, "{:?}: a filter for {value:?}", db.kind);
    }
    reader.close().await;
}

/// Typed as `0xAB`, or as the cell shows them, they're saved as those bytes and show the same;
/// beside them, the same letters in a column for text stay letters.
async fn bytes_typed_in_a_cell_are_those_bytes(db: &Db) {
    let (type_name, own) = match db.kind {
        Kind::Postgres => ("BYTEA", "\\xab"),
        Kind::Mysql | Kind::Mariadb => ("BLOB", "0xAB"),
        Kind::Sqlite => ("BLOB", "X'AB'"),
        // Its cells are letters, not hex: src/db/duckdb_driver/tests/changing.rs.
        Kind::Duckdb => return,
        Kind::Clickhouse => unreachable!(),
    };
    let table = db.q("files");
    db.exec(&format!(
        "CREATE TABLE {table} (id INTEGER PRIMARY KEY, body {type_name} NULL, words TEXT NULL){}",
        db.kind.table_options()
    ))
    .await;
    db.exec(&format!("INSERT INTO {table} VALUES (1, NULL, 'x'), (2, NULL, NULL)")).await;
    let info = db.table("files").await;
    let shape = db.shape(&info).await;
    let (body, words) = (col(&shape, "body"), col(&shape, "words"));
    let d = db.d();
    for typed in ["0xAB", own, "0x"] {
        let rows = browse::page(&db.session, &info.table, &shape, 0, 10, None).await.unwrap();
        let had = |at: usize| -> Option<Value> {
            let form = shape.form(d, &rows[0], at);
            rows[0][at].as_deref().map(|text| Value { text: text.to_owned(), form })
        };
        let mut changes = ChangeSet::default();
        for at in [body, words] {
            let before = had(at);
            let value = d.typed(&shape.columns[at], Holds::from(before.as_ref()), typed).unwrap();
            assert_eq!(value.form == Form::Bytes, at == body, "{:?}: {typed}", db.kind);
            changes.stage(&info, &shape, shape.row_key(db.d(), &rows[0]).unwrap(), at, before, Some(value));
        }
        db.commit(&changes).await;

        let rows = browse::page(&db.session, &info.table, &shape, 0, 10, None).await.unwrap();
        let hex = if typed == "0x" { "" } else { "AB" };
        assert_eq!(rows[0][body].as_deref(), Some(d.shown_bytes(hex).as_str()), "{:?}: {typed}", db.kind);
        assert_eq!(rows[0][words].as_deref(), Some(typed), "{:?}", db.kind);
        assert_eq!(shape.form(d, &rows[0], body), Form::Bytes, "{:?}: {typed}", db.kind);
        assert_eq!(shape.form(d, &rows[0], words), Form::Text, "{:?}: {typed}", db.kind);
        assert_eq!(shape.form(d, &rows[1], body), Form::Text, "{:?}: NULL", db.kind);
        // As the database counts them.
        let size = if db.kind == Kind::Postgres { "octet_length" } else { "length" };
        let bytes = db.one(&format!("SELECT {size}(body) FROM {table} WHERE id = 1")).await;
        assert_eq!(bytes, Some((hex.len() / 2).to_string()), "{:?}: {typed}", db.kind);
    }
    let shown = browse::page(&db.session, &info.table, &shape, 0, 1, None).await.unwrap();
    let holds = if shape.form(d, &shown[0], body) == Form::Bytes { Holds::Bytes } else { Holds::Text };
    for not in ["hello", "AB", "", "0xABC"] {
        assert!(d.typed(&shape.columns[body], holds, not).is_err(), "{:?}: {not:?}", db.kind);
    }
}

/// Has the list show only `name`. The other tests' tables are in it too, and one that comes or
/// goes between a look at where a row is and the click on it has another table opened.
fn only_in_the_list(app: &mut common::WorkspaceApp, name: &str) {
    use egui_kittest::kittest::Queryable;
    app.get_by_label("Filter tables and views").focus();
    app.run_ok();
    app.event(egui::Event::Text(name.to_owned()));
    app.run_ok();
}

/// In the app's own window, connected as this test is, on a thread of its own: the window blocks
/// on its connection, which the tests' threads can't.
async fn in_a_window(db: &Db, what: impl FnOnce(&mut common::WorkspaceApp) + Send + 'static) {
    in_a_window_on(db, Environment::Local, what).await;
}

/// The same, in one that hears nothing of its server until `HeldBack` is dropped.
async fn in_a_window_held_back(
    db: &Db,
    what: impl FnOnce(&mut common::WorkspaceApp, common::HeldBack) + Send + 'static,
) {
    let (mut config, password) = (db.config.clone(), db.password.clone());
    config.environment = Environment::Local;
    let done = tokio::task::spawn_blocking(move || {
        let (mut app, held) = common::workspace_held_back(config, password, egui::vec2(1500.0, 800.0));
        what(&mut app, held);
    });
    if let Err(e) = done.await {
        std::panic::resume_unwind(e.into_panic());
    }
}

async fn in_a_window_on(
    db: &Db,
    environment: Environment,
    what: impl FnOnce(&mut common::WorkspaceApp) + Send + 'static,
) {
    let (mut config, password) = (db.config.clone(), db.password.clone());
    config.environment = environment;
    let done = tokio::task::spawn_blocking(move || {
        let size = egui::vec2(1500.0, 800.0);
        what(&mut common::workspace_with(config, password, egui::Theme::Light, 1.0, size));
    });
    if let Err(e) = done.await {
        std::panic::resume_unwind(e.into_panic());
    }
}

/// Typed in and cleared again, it's as if it never was: the column's default, NULL, or still
/// needed, never empty text, which has to be asked for (until 26 Dec 2026 it was saved, in a
/// column of numbers too; ISSUES-OTHERS.md, 5).
async fn a_new_row_s_cell_cleared_is_left_to_the_database(db: &Db) {
    use egui::{Event, Key, Modifiers, PointerButton, Role};
    use egui_kittest::kittest::{NodeT, Queryable};
    let table = db.t("signups");
    db.exec(&format!(
        "CREATE TABLE {} (code VARCHAR(20) NOT NULL PRIMARY KEY, name VARCHAR(20) NOT NULL, \
         plan VARCHAR(20) DEFAULT 'free' NOT NULL, seats INTEGER DEFAULT 3 NOT NULL, note VARCHAR(20), \
         origin VARCHAR(20) DEFAULT 'web' NOT NULL)",
        db.q("signups")
    ))
    .await;
    db.exec(&format!("INSERT INTO {} VALUES ('old', 'Grace', 'pro', 9, 'x', 'app')", db.q("signups"))).await;
    let kind = db.kind;
    in_a_window(db, move |app| {
        // The others' tables are in the list too.
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(table.clone()));
        common::wait_until(app, "the table", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &table).is_some()
        });
        common::double_click(app, Role::ListBoxOption, &table);
        common::wait_until(app, "the grid", |a| a.query_by_role_and_label(Role::Grid, &table).is_some());
        common::wait_for_structure(app);
        app.get_by_role_and_label(Role::Grid, &table).focus();
        app.run_ok();
        app.key_press_modifiers(Modifiers::COMMAND, Key::I);
        app.run_ok();
        // It opens on the first column it needs.
        app.key_press(Key::Escape);
        app.run_ok();

        // Types over what's in the new row's cell in this column, and leaves it by Return.
        let put = |app: &mut common::WorkspaceApp, column: usize, text: &str| {
            app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowUp);
            app.key_press_modifiers(Modifiers::COMMAND, Key::ArrowLeft);
            (0..column).for_each(|_| app.key_press(Key::ArrowRight));
            app.key_press(Key::Enter);
            app.run_ok();
            app.key_press_modifiers(Modifiers::COMMAND, Key::A);
            match text {
                "" => app.key_press(Key::Backspace),
                text => app.event(Event::Text(text.to_owned())),
            }
            app.key_press(Key::Enter);
            app.run_ok();
        };
        // What the new row's cells show, left to right.
        let shown = |app: &common::WorkspaceApp| -> Vec<String> {
            let drawn = common::painted(app);
            let grid = app.get_by_role_and_label(Role::Grid, &table).rect();
            let inside = |r: &egui::Rect| grid.contains(r.center());
            let (_, _, new) =
                drawn.iter().find(|(text, _, r)| text == "+" && inside(r)).expect("the new row's mark");
            let on_it = |r: &egui::Rect| inside(r) && (r.center().y - new.center().y).abs() < 6.0;
            let mut row: Vec<_> = drawn.iter().filter(|(_, _, r)| on_it(r)).collect();
            row.sort_by(|a, b| a.2.left().total_cmp(&b.2.left()));
            row.into_iter().map(|(text, ..)| text.clone()).skip(1).collect()
        };
        put(app, 0, "new");
        // ClickHouse has a value for every column that takes no NULL, and asks for none.
        let needs = if kind == Kind::Clickhouse { "default" } else { "required" };
        assert_eq!(shown(app), ["new", needs, "default", "default", "NULL", "default"], "{kind:?}");
        for (column, typed) in [(1, "Ada"), (2, "team"), (3, "7"), (4, "hello")] {
            put(app, column, typed);
        }
        assert_eq!(shown(app), ["new", "Ada", "team", "7", "hello", "default"], "{kind:?}");
        for column in 1..=4 {
            put(app, column, "");
        }
        assert_eq!(shown(app), ["new", needs, "default", "default", "NULL", "default"], "{kind:?}");
        let waits = app.get_by_role_and_label(Role::Button, "Commit").accesskit_node().is_disabled();
        assert_eq!(waits, needs == "required", "{kind:?}: for the name");
        put(app, 1, "Ada");

        // Empty text where it's asked for, on a cell nothing was typed in.
        let drawn = common::painted(app);
        let origin = drawn.iter().filter(|(text, ..)| text == "default");
        let at = origin.max_by(|a, b| a.2.left().total_cmp(&b.2.left())).unwrap().2.center();
        app.event(Event::PointerMoved(at));
        app.run_ok();
        for pressed in [true, false] {
            let (button, modifiers) = (PointerButton::Secondary, Modifiers::NONE);
            app.event(Event::PointerButton { pos: at, button, pressed, modifiers });
        }
        app.run_ok();
        app.get_by_role_and_label(Role::Button, "Set to empty").click();
        app.run_ok();
        app.key_press_modifiers(Modifiers::COMMAND, Key::S);
        common::wait_for(app, "Committed");
    })
    .await;
    let new = db.rows(&format!("SELECT * FROM {} WHERE code = 'new'", db.q("signups"))).await;
    let want = [Some("new"), Some("Ada"), Some("free"), Some("3"), None, Some("")];
    assert_eq!(new, [want.map(|v| v.map(str::to_owned)).to_vec()], "{kind:?}");
}

async fn awkward_names_work_everywhere(db: &Db) {
    let table = db.q("Odd \"Name\" ü");
    let columns = ["select", "a b", "MixedCase", "it's", "ü"];
    let ddl = format!(
        "CREATE TABLE {table} ({} INTEGER PRIMARY KEY, {} TEXT, {} TEXT, {} TEXT, {} TEXT){}",
        db.c(columns[0]),
        db.c(columns[1]),
        db.c(columns[2]),
        db.c(columns[3]),
        db.c(columns[4]),
        db.kind.table_options()
    );
    db.exec(&ddl).await;
    db.exec(&format!("INSERT INTO {table} VALUES (1, 'one', 'two', 'three', 'four')")).await;
    let info = db.table("Odd \"Name\" ü").await;
    let shape = db.shape(&info).await;
    let names: Vec<&str> = shape.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, columns, "{:?}", db.kind);
    let rows = browse::page(&db.session, &info.table, &shape, 0, 10, None).await.unwrap();
    assert_eq!(texts(&rows)[0][..5], some(&["1", "one", "two", "three", "four"]), "{:?}", db.kind);
    let structure = db::structure::structure(&db.session, &info.table).await.unwrap();
    let defined: Vec<&str> = structure.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(defined, columns, "{:?}", db.kind);

    // An edit on it lands.
    let mut changes = ChangeSet::default();
    let key = shape.row_key(db.d(), &rows[0]).unwrap();
    changes.stage(&info, &shape, key, col(&shape, "a b"), Some("one".into()), Some("uno".into()));
    db.commit(&changes).await;
    let value = db.one(&format!("SELECT {} FROM {table}", db.c("a b"))).await;
    assert_eq!(value.as_deref(), Some("uno"), "{:?}", db.kind);

    // A filter and a sort name its columns.
    let reader = db.session.read_only();
    let view =
        RowsView { filter: format!("{} = 'uno'", db.c("a b")), order: format!("{} DESC", db.c("MixedCase")) };
    let rows = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 10, None)
        .await
        .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    assert_eq!(rows.len(), 1, "{:?}", db.kind);
    reader.close().await;
}

// ---------------------------------------------------------------- structure

async fn structure_describes_columns_keys_indexes_and_foreign_keys(db: &Db) {
    let options = db.kind.table_options();
    let parent = format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, title VARCHAR(50) NOT NULL){options}",
        db.q("parent")
    );
    db.exec(&parent).await;
    let child = format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL, code VARCHAR(20) NOT NULL, \
         status VARCHAR(10) NOT NULL DEFAULT 'new', seen DATE, \
         FOREIGN KEY (parent_id) REFERENCES {} (id)){options}",
        db.q("child"),
        db.q("parent")
    );
    db.exec(&child).await;
    db.exec(&format!("CREATE UNIQUE INDEX {} ON {} (code)", db.q("child_code"), db.q("child"))).await;
    db.exec(&format!("CREATE INDEX {} ON {} (seen)", db.q("child_seen"), db.q("child"))).await;

    let info = db.table("child").await;
    let s = db::structure::structure(&db.session, &info.table)
        .await
        .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    let names: Vec<&str> = s.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["id", "parent_id", "code", "status", "seen"], "{:?}", db.kind);
    let column = |name: &str| s.columns.iter().find(|c| c.name == name).unwrap();
    assert!(column("id").primary_key, "{:?}", db.kind);
    assert!(!column("code").nullable && column("seen").nullable, "{:?}", db.kind);
    let default = column("status").default.clone().unwrap_or_default();
    assert!(default.contains("new"), "{:?}: default {default:?}", db.kind);

    let index = |name: &str| s.indexes.iter().find(|i| i.name == db.t(name));
    let code = index("child_code").unwrap_or_else(|| panic!("{:?}: {:?}", db.kind, s.indexes));
    assert!(code.unique, "{:?}", db.kind);
    let seen = index("child_seen").unwrap_or_else(|| panic!("{:?}: {:?}", db.kind, s.indexes));
    assert!(!seen.unique, "{:?}", db.kind);

    assert_eq!(s.foreign_keys.len(), 1, "{:?}: {:?}", db.kind, s.foreign_keys);
    let key = &s.foreign_keys[0];
    assert_eq!(key.columns, ["parent_id"], "{:?}", db.kind);
    assert_eq!(key.target.name, db.t("parent"), "{:?}", db.kind);
    assert_eq!(key.target_columns, ["id"], "{:?}", db.kind);
    assert!(s.ddl.contains(&db.t("child")), "{:?}: the DDL names the table", db.kind);

    let parent = db.table("parent").await;
    let p = db::structure::structure(&db.session, &parent.table).await.unwrap();
    assert_eq!(p.referenced_by.len(), 1, "{:?}: the parent knows its child", db.kind);
}

/// PostgreSQL keeps a key of its own for each partition a key points at, and for each it's
/// inherited by, and Structure listed them all (found with ISSUES-OTHERS.md, 25). The others
/// have no key to or from a table in partitions, so theirs are ordinary ones.
async fn a_key_to_or_from_a_partitioned_table_is_listed_once(db: &Db) {
    let options = db.kind.table_options();
    let parted = match db.kind {
        Kind::Postgres => " PARTITION BY HASH (id)",
        Kind::Sqlite | Kind::Mysql | Kind::Mariadb | Kind::Duckdb | Kind::Clickhouse => "",
    };
    let (payments, refunds) = (db.q("payments"), db.q("refunds"));
    // A key to itself too, and two from one table to the other.
    db.exec(&format!(
        "CREATE TABLE {payments} (id INTEGER PRIMARY KEY, again INTEGER, \
         FOREIGN KEY (again) REFERENCES {payments} (id)){parted}{options}"
    ))
    .await;
    let mut refunds_of = vec!["refunds"];
    if !parted.is_empty() {
        // Each in two, the second in one more again.
        for table in ["payments", "refunds"] {
            if table == "refunds" {
                refunds_table(db, &refunds, &payments, parted, options).await;
            }
            let part = |of: &str, name: &str, rest: &str, n: usize, all: usize| {
                format!(
                    "CREATE TABLE {} PARTITION OF {} FOR VALUES WITH (MODULUS {all}, REMAINDER {n}){rest}",
                    db.q(name),
                    db.q(of)
                )
            };
            db.exec(&part(table, &format!("{table}_a"), "", 0, 2)).await;
            db.exec(&part(table, &format!("{table}_b"), parted, 1, 2)).await;
            db.exec(&part(&format!("{table}_b"), &format!("{table}_b_a"), "", 0, 1)).await;
        }
        refunds_of.extend(["refunds_a", "refunds_b", "refunds_b_a"]);
    } else {
        refunds_table(db, &refunds, &payments, parted, options).await;
    }

    for table in refunds_of {
        let info = db.table(table).await;
        let s = db::structure::structure(&db.session, &info.table).await.unwrap();
        let mut keys: Vec<(String, String)> =
            s.foreign_keys.iter().map(|k| (k.columns.join(","), k.target.name.clone())).collect();
        keys.sort();
        let to = |column: &str| (column.to_owned(), db.t("payments"));
        assert_eq!(keys, [to("instead_of"), to("payment_id")], "{:?}: {table}", db.kind);
        assert_eq!(s.ddl.matches("FOREIGN KEY").count(), 2, "{:?}: {table}: {}", db.kind, s.ddl);
    }

    let mut payments_of = vec!["payments"];
    if !parted.is_empty() {
        payments_of.extend(["payments_a", "payments_b", "payments_b_a"]);
    }
    for table in payments_of {
        let info = db.table(table).await;
        let s = db::structure::structure(&db.session, &info.table).await.unwrap();
        let mut from: Vec<(String, String)> =
            s.referenced_by.iter().map(|r| (r.table.name.clone(), r.columns.join(","))).collect();
        from.sort();
        let of = |table: &str, column: &str| (db.t(table), column.to_owned());
        let expected = [of("payments", "again"), of("refunds", "instead_of"), of("refunds", "payment_id")];
        assert_eq!(from, expected, "{:?}: {table}", db.kind);
        let own: Vec<&str> = s.foreign_keys.iter().map(|k| k.target.name.as_str()).collect();
        assert_eq!(own, [db.t("payments")], "{:?}: {table}", db.kind);
    }

    // The AI is told each once as well.
    let told = db::check::schema_text(&db.session, 1_000_000).await.unwrap();
    let name = db.t("refunds");
    let about: usize = told
        .lines()
        .skip_while(|l| !l.contains(&format!("{name} (")) && !l.contains(&format!("{name}\" (")))
        .take_while(|l| !l.is_empty())
        .map(|l| l.to_uppercase().matches("REFERENCES").count())
        .sum();
    assert_eq!(about, 2, "{:?}: {told}", db.kind);
}

async fn refunds_table(db: &Db, refunds: &str, payments: &str, parted: &str, options: &str) {
    db.exec(&format!(
        "CREATE TABLE {refunds} (id INTEGER PRIMARY KEY, payment_id INTEGER, instead_of INTEGER, \
         FOREIGN KEY (payment_id) REFERENCES {payments} (id), \
         FOREIGN KEY (instead_of) REFERENCES {payments} (id)){parted}{options}"
    ))
    .await;
}

async fn relations_show_both_ends_of_a_foreign_key(db: &Db) {
    let options = db.kind.table_options();
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY){options}", db.q("team"))).await;
    let member = format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, team_id INTEGER, FOREIGN KEY (team_id) REFERENCES {} (id)){options}",
        db.q("member"),
        db.q("team")
    );
    db.exec(&member).await;
    for (from, other) in [("member", "team"), ("team", "member")] {
        let info = db.table(from).await;
        let near = relations::neighbourhood(&db.session, &info.table, &info.label)
            .await
            .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
        let cards: Vec<&str> = near.cards.iter().map(|c| c.table.name.as_str()).collect();
        assert!(cards.contains(&db.t(other).as_str()), "{:?}: from {from}: {cards:?}", db.kind);
        assert!(!near.links.is_empty(), "{:?}: from {from}", db.kind);
    }
}

// ---------------------------------------------------------------- writing

async fn a_commit_lands_whole(db: &Db) {
    let info = db.people(3).await;
    let shape = db.shape(&info).await;
    let rows = browse::page(&db.session, &info.table, &shape, 0, 10, None).await.unwrap();
    let key = |i: usize| shape.row_key(db.d(), &rows[i]).unwrap();
    let mut changes = ChangeSet::default();
    for (row, name, to) in [(0, "name", Some("renamed")), (1, "score", Some("7.25")), (2, "note", None)] {
        let at = col(&shape, name);
        let was = rows[row][at].as_deref().map(Into::into);
        changes.stage(&info, &shape, key(row), at, was, to.map(Into::into));
    }
    db.commit(&changes).await;
    let after = db.rows(&format!("SELECT name, score, note FROM {} ORDER BY id", db.q("people"))).await;
    assert_eq!(after[0][0].as_deref(), Some("renamed"), "{:?}", db.kind);
    let score: f64 = after[1][1].as_deref().unwrap().parse().unwrap();
    assert!((score - 7.25).abs() < 1e-9, "{:?}: {score}", db.kind);
    assert_eq!(after[2][2], None, "{:?}: set to NULL", db.kind);
}

async fn a_failed_commit_changes_nothing(db: &Db) {
    let info = db.people(3).await;
    let shape = db.shape(&info).await;
    let rows = browse::page(&db.session, &info.table, &shape, 0, 10, None).await.unwrap();
    let key = |i: usize| shape.row_key(db.d(), &rows[i]).unwrap();
    let mut changes = ChangeSet::default();
    changes.stage(&info, &shape, key(0), col(&shape, "name"), Some("p01".into()), Some("landed?".into()));
    // name is NOT NULL: this one fails, after the first has run.
    changes.stage(&info, &shape, key(1), col(&shape, "name"), Some("p02".into()), None);
    let statements: Vec<_> = changes.statements(db.d()).into_iter().flat_map(|t| t.statements).collect();
    let failed = write::commit(&db.session, &statements, &[]).await.unwrap_err();
    assert!(!failed.edits_landed, "{:?}: {:?}", db.kind, failed.failure);
    assert!(!failed.failure.broken, "{:?}: a refused value isn't a lost connection", db.kind);
    let names = db.rows(&format!("SELECT name FROM {} ORDER BY id", db.q("people"))).await;
    assert_eq!(column(&names, 0), some(&["p01", "p02", "p03"]), "{:?}: nothing landed", db.kind);
}

/// What the window sends for what's staged: rows, then each table, then what's done to whole
/// ones. Nothing the app would stop is let through.
fn runs(db: &Db, changes: &ChangeSet) -> (Vec<write::Statement>, Vec<write::SchemaRun>) {
    let edits = changes.statements(db.d()).into_iter().flat_map(|t| t.statements).collect();
    let mut runs = Vec::new();
    for t in changes.schema(db.d(), db.session.can()) {
        let stopped: Vec<_> = t.troubles.iter().filter(|t| t.block).collect();
        assert!(stopped.is_empty(), "{:?}: {stopped:?}", db.kind);
        let plan = t.plan.unwrap_or_else(|why| panic!("{:?}: {why}", db.kind));
        runs.push(plan.run(&t.table));
    }
    for a in changes.actions() {
        runs.push(write::SchemaRun::of(a.action.statements(db.d(), &a.table)));
    }
    (edits, runs)
}

async fn make(db: &Db, changes: &ChangeSet) {
    let (edits, runs) = runs(db, changes);
    let made = write::commit(&db.session, &edits, &runs).await;
    made.unwrap_or_else(|f| panic!("{:?}: {:?}\n{runs:#?}", db.kind, f.failure));
}

/// The structure of one of the test's tables, and what's staged on it by `edit`.
async fn altered(db: &Db, name: &str, edit: impl FnOnce(&mut Alter)) -> ChangeSet {
    let info = db.table(name).await;
    let s = structure::structure(&db.session, &info.table).await.unwrap();
    let mut changes = ChangeSet::default();
    changes.edit_alter(&info, &std::sync::Arc::new(s), true, edit);
    changes
}

/// Its columns, `!` after one that isn't NULL, and its indexes' columns, `!` where they're unique.
async fn made_of(db: &Db, name: &str) -> String {
    let info = db.table(name).await;
    let s = structure::structure(&db.session, &info.table).await.unwrap();
    let not = |yes: bool| if yes { "!" } else { "" };
    let columns = s.columns.iter().map(|c| format!("{}{}", c.name, not(!c.nullable)));
    let indexes = s.indexes.iter().filter(|i| i.kind != structure::IndexKind::PrimaryKey);
    let indexes = indexes.map(|i| format!("[{}{}]", i.covers.join(" "), not(i.unique)));
    columns.chain(indexes).collect::<Vec<_>>().join(" ")
}

/// A type for a column that takes a NULL or doesn't: ClickHouse says it there.
fn typed(db: &Db, type_name: &str, nullable: bool) -> String {
    match db.kind {
        Kind::Clickhouse => alter::clickhouse::with_null(type_name, nullable).unwrap(),
        Kind::Sqlite | Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Duckdb => type_name.to_owned(),
    }
}

fn column_of(
    db: &Db,
    a: &mut Alter,
    name: &str,
    type_name: &str,
    nullable: bool,
    default: Option<&str>,
) -> u64 {
    let id = a.next_id();
    let type_name = typed(db, type_name, nullable);
    a.added.push(alter::NewColumn {
        id,
        name: name.into(),
        type_name,
        nullable,
        default: default.map(str::to_owned),
        comment: None,
    });
    id
}

fn index_on(a: &mut Alter, columns: Vec<ColumnRef>, unique: bool) {
    let id = a.next_id();
    a.new_indexes.push(alter::NewIndex {
        id,
        name: String::new(),
        columns,
        descending: Default::default(),
        unique,
        method: None,
        condition: None,
        replaces: None,
        key: false,
        drops_first: Vec::new(),
    });
}

/// A table's whole life by what the app stages, a commit at a time, with nothing in SQL but
/// its rows: made with a column that numbers itself and a key to another table, changed in
/// each way there is, renamed, emptied and deleted.
async fn a_table_is_made_changed_and_deleted(db: &Db) {
    use ottosql::db::tables::TableAction;
    let kind = db.kind;
    let people = db.people(3).await;
    let whole = if kind == Kind::Sqlite { "INTEGER" } else { "BIGINT" };
    // None of ClickHouse's is, and it has no keys to other tables.
    let unique = kind != Kind::Clickhouse;
    // The key's two sides are of one type, as MySQL and DuckDB want them.
    let id_type = {
        let s = structure::structure(&db.session, &people.table).await.unwrap();
        s.columns[0].type_name.clone()
    };
    let new = browse::TableRef { name: "new".into(), ..people.table.clone() };
    let blank = structure::Structure { server: db.session.server(), ..Default::default() };
    let mut changes = ChangeSet::default();
    changes.start_table(&new, std::sync::Arc::new(blank), |a| {
        // ClickHouse has no column that counts, and a default that gives numbers does for one.
        let own = (kind == Kind::Clickhouse).then_some(alter::clickhouse::NUMBERS);
        let id = column_of(db, a, "id", whole, false, own);
        let mut new = alter::NewTable { name: db.t("bills"), ..Default::default() };
        match kind {
            Kind::Clickhouse => new.keeps.sorted = vec![id],
            _ => (new.primary, new.numbered) = (vec![id], Some(id)),
        }
        a.create = Some(new);
        let person = column_of(db, a, "person", &id_type, true, None);
        column_of(db, a, "total", "NUMERIC(10,2)", false, Some("1.5"));
        let code = column_of(db, a, "code", "VARCHAR(20)", true, None);
        index_on(a, vec![ColumnRef::Added(code)], unique);
        if db.session.can().foreign_keys {
            let id = a.next_id();
            a.new_keys.push(alter::NewKey {
                id,
                name: String::new(),
                columns: vec![ColumnRef::Added(person)],
                target: people.table.clone(),
                target_label: people.label.clone(),
                target_columns: vec!["id".into()],
                target_types: vec![id_type.clone()],
                on_update: "NO ACTION".into(),
                on_delete: "NO ACTION".into(),
                replaces: None,
            });
        }
        let id = a.next_id();
        a.new_checks.push(alter::NewCheck {
            id,
            name: String::new(),
            expression: "total > 0".into(),
            replaces: None,
        });
    });
    make(db, &changes).await;
    let bills = db.q("bills");
    db.exec(&format!("INSERT INTO {bills} (person, code) VALUES (1, 'a'), (2, 'b')")).await;
    // And it puts the default where a NULL can't go.
    let bad: &[&str] = match kind {
        Kind::Clickhouse => &["(1, -5, 'c')"],
        _ => &["(77, 5, 'c')", "(1, -5, 'c')", "(1, 5, 'a')", "(1, NULL, 'c')"],
    };
    for bad in bad {
        let put = format!("INSERT INTO {bills} (person, total, code) VALUES {bad}");
        assert!(db.try_exec(&put).await.is_err(), "{kind:?}: {bad} went in");
    }
    let rows = db.rows(&format!("SELECT id, person, code FROM {bills} ORDER BY id")).await;
    if kind == Kind::Clickhouse {
        assert_eq!((column(&rows, 1), column(&rows, 2)), (some(&["1", "2"]), some(&["a", "b"])));
        assert!(rows[0][0] != rows[1][0] && rows[0][0].as_deref() != Some("0"), "{rows:?}");
    } else {
        assert_eq!(rows, [some(&["1", "1", "a"]), some(&["2", "2", "b"])], "{kind:?}: it numbers its rows");
    }
    let index = if unique { "[code!]" } else { "[code]" };
    assert_eq!(
        made_of(db, "bills").await,
        format!("id! person total! code {index}{}", extra(kind)),
        "{kind:?}"
    );

    // On its own first: DuckDB changes no column while there's an index.
    let index = db.table("bills").await;
    let s = structure::structure(&db.session, &index.table).await.unwrap();
    let of_code = s.indexes.iter().find(|i| i.covers == ["code"]).unwrap().name.clone();
    make(
        db,
        &altered(db, "bills", |a| {
            a.dropped_indexes.insert(of_code);
        })
        .await,
    )
    .await;
    make(
        db,
        &altered(db, "bills", |a| {
            column_of(db, a, "note", "VARCHAR(50)", true, Some("'none'"));
            column_of(db, a, "seats", whole, false, Some("4"));
            a.renamed.insert("code".into(), "Its code".into());
            a.nullable.insert("code".into(), false);
            a.defaults.insert("code".into(), Some("'x'".into()));
        })
        .await,
    )
    .await;
    let now = "id! person total! Its code! note seats!".to_owned() + extra(kind);
    assert_eq!(made_of(db, "bills").await, now, "{kind:?}");
    db.exec(&format!("INSERT INTO {bills} (person) VALUES (3)")).await;
    let read = format!("SELECT {}, note, seats FROM {bills} ORDER BY id", db.c("Its code"));
    let rows = db.rows(&read).await;
    assert_eq!(
        rows,
        [some(&["a", "none", "4"]), some(&["b", "none", "4"]), some(&["x", "none", "4"])],
        "{kind:?}"
    );

    make(
        db,
        &altered(db, "bills", |a| {
            a.retyped.insert("seats".into(), "VARCHAR(30)".into());
            a.nullable.insert("seats".into(), true);
            a.defaults.insert("seats".into(), None);
            index_on(
                a,
                vec![ColumnRef::Existing("Its code".into()), ColumnRef::Existing("seats".into())],
                false,
            );
        })
        .await,
    )
    .await;
    let now = "id! person total! Its code! note seats [Its code seats]".to_owned() + extra(kind);
    assert_eq!(made_of(db, "bills").await, now, "{kind:?}");
    db.exec(&db.update(&bills, "seats = 'many'", "person = 1")).await;
    let named = structure::structure(&db.session, &index.table).await.unwrap();
    let named = named.indexes.iter().find(|i| i.covers.len() == 2).unwrap().name.clone();
    make(
        db,
        &altered(db, "bills", |a| {
            a.dropped_indexes.insert(named);
        })
        .await,
    )
    .await;
    make(db, &altered(db, "bills", |a| a.dropped.extend(["note".to_owned(), "seats".to_owned()])).await)
        .await;
    assert_eq!(
        made_of(db, "bills").await,
        "id! person total! Its code!".to_owned() + extra(kind),
        "{kind:?}"
    );
    assert_eq!(db.count("bills").await, 3, "{kind:?}: its rows are all there");

    // Whole tables: DuckDB keeps the name of one with a key, so it's another that's renamed.
    let act = async |name: &str, action: TableAction| {
        let mut changes = ChangeSet::default();
        changes.stage_action(&db.table(name).await, action);
        make(db, &changes).await;
    };
    db.exec(&format!("CREATE TABLE {} (n INTEGER){}", db.q("spare"), kind.table_options())).await;
    db.exec(&format!("INSERT INTO {} VALUES (1), (2)", db.q("spare"))).await;
    act("spare", TableAction::Rename { to: db.t("Kept"), views: Vec::new() }).await;
    assert_eq!(db.count("Kept").await, 2, "{kind:?}");
    act("Kept", TableAction::Truncate { also: Vec::new(), restart: false }).await;
    assert_eq!(db.count("Kept").await, 0, "{kind:?}");
    let left = structure::structure(&db.session, &index.table).await.unwrap();
    let sequences = match db.d() {
        ottosql::db::dialect::Dialect::Duckdb => alter::duckdb::own_sequences(&index.table, &left),
        _ => Vec::new(),
    };
    assert_eq!(sequences.len(), usize::from(kind == Kind::Duckdb), "{kind:?}");
    for (name, sequences) in [("Kept", Vec::new()), ("bills", sequences), ("people", Vec::new())] {
        act(name, TableAction::Delete { cascade: false, views: Vec::new(), keys: Vec::new(), sequences })
            .await;
    }
    assert!(db.own_tables().await.is_empty(), "{kind:?}");
}

/// A column's new name is all that changes about it, and so is an index's; and what's changed in
/// the same commit is changed on it by that name. MariaDB before 10.5.2 can't rename by name, and
/// is given the whole of it again. In MariaDB, a column's own check named it as it was, so any
/// other change to it was refused.
async fn a_renamed_column_or_index_keeps_all_it_was_given(db: &Db) {
    let kind = db.kind;
    // DuckDB changes no column there's an index, a key or a check on, and MySQL renames none
    // that a check names.
    let (tied, checked) = match kind {
        Kind::Duckdb => (false, false),
        Kind::Mysql => (true, false),
        Kind::Sqlite | Kind::Postgres | Kind::Mariadb | Kind::Clickhouse => (true, true),
    };
    let (check, own) = match checked {
        // None of ClickHouse's is a column's own.
        true if kind == Kind::Clickhouse => (
            "",
            ", CONSTRAINT more CHECK amount > 0, CONSTRAINT amount_whole CHECK amount < 100 OR person IS NULL",
        ),
        true => (" CHECK (amount > 0)", ", CONSTRAINT amount_whole CHECK (amount < 100 OR person IS NULL)"),
        false => ("", ""),
    };
    let comment = match kind {
        Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => " COMMENT 'the amount, it''s `amount`'",
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb => "",
    };
    db.people(3).await;
    let key = if tied && db.session.can().foreign_keys {
        format!(", CONSTRAINT {} FOREIGN KEY (person) REFERENCES {} (id)", db.q("fk"), db.q("people"))
    } else {
        String::new()
    };
    let made = format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, person INTEGER, \
         amount INTEGER NOT NULL DEFAULT 5{comment}{check}, untouched INTEGER DEFAULT 1{own}{key}){}",
        db.q("sums"),
        kind.table_options()
    );
    db.exec(&made).await;
    match kind {
        Kind::Postgres | Kind::Duckdb => {
            let said = format!("COMMENT ON COLUMN {}.amount IS 'the amount, it''s `amount`'", db.q("sums"));
            db.exec(&said).await;
        }
        Kind::Sqlite | Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => {}
    }
    if tied {
        let by = match kind {
            Kind::Mysql | Kind::Mariadb => " COMMENT 'by amount'",
            Kind::Clickhouse => " TYPE set(9)",
            Kind::Sqlite | Kind::Postgres | Kind::Duckdb => "",
        };
        db.exec(&format!("CREATE INDEX {} ON {} (amount){by}", db.q("by_amount"), db.q("sums"))).await;
    }
    db.exec(&format!("INSERT INTO {} (id, person, amount) VALUES (1, 1, 41), (2, 2, 42)", db.q("sums")))
        .await;

    let sums = db.table("sums").await;
    let read = async || structure::structure(&db.session, &sums.table).await.unwrap();
    let holds = async |name: &str| {
        let (sums, name) = (db.q("sums"), db.c(name));
        db.exec(&format!("INSERT INTO {sums} (id) VALUES (3)")).await;
        let got = db.rows(&format!("SELECT {name} FROM {sums} ORDER BY id")).await;
        assert_eq!(column(&got, 0), some(&["41", "42", "5"]), "{kind:?}: its values and default");
        db.exec(&format!("DELETE FROM {sums} WHERE id = 3")).await;
        for bad in [-1, 100] {
            let put = format!("INSERT INTO {sums} (id, person, {name}) VALUES (4, 1, {bad})");
            assert_eq!(db.try_exec(&put).await.is_err(), checked, "{kind:?}: {bad}");
            db.exec(&format!("DELETE FROM {sums} WHERE id = 4")).await;
        }
    };
    let said = (kind != Kind::Sqlite).then_some("the amount, it's `amount`");

    let new = "Its amount";
    make(db, &altered(db, "sums", |a| _ = a.renamed.insert("amount".into(), new.into())).await).await;
    let s = read().await;
    let its = s.columns.iter().find(|c| c.name == new).unwrap();
    assert!(!its.nullable && its.default.as_deref() == Some("5"), "{kind:?}: {its:?}");
    assert_eq!(its.comment.as_deref(), said, "{kind:?}");
    assert_eq!(s.checks.len(), 2 * usize::from(checked), "{kind:?}: {:?}", s.checks);
    let own = s.checks.iter().filter(|k| k.in_column).count();
    assert_eq!(own, usize::from(kind == Kind::Mariadb), "{kind:?}: {:?}", s.checks);
    holds(new).await;

    // Its name and all else at once.
    let wide = if kind == Kind::Sqlite { "INT" } else { "BIGINT" };
    let changes = altered(db, "sums", |a| {
        a.renamed.insert(new.into(), "amount".into());
        a.renamed.insert("untouched".into(), "touched".into());
        a.retyped.insert(new.into(), wide.into());
        a.nullable.insert(new.into(), true);
    });
    make(db, &changes.await).await;
    let s = read().await;
    let its = s.columns.iter().find(|c| c.name == "amount").unwrap();
    assert!(its.nullable && its.default.as_deref() == Some("5"), "{kind:?}: {its:?}");
    let wides = its.type_name.eq_ignore_ascii_case(wide) || its.type_name.starts_with("bigint");
    assert!(wides || its.type_name == "Nullable(Int64)", "{its:?}");
    assert_eq!(its.comment.as_deref(), said, "{kind:?}");
    assert!(s.columns.iter().any(|c| c.name == "touched"), "{kind:?}");
    holds("amount").await;

    if !tied {
        return;
    }
    let index = s.indexes.iter().find(|i| i.name == db.t("by_amount")).unwrap();
    let changes = altered(db, "sums", |a| {
        let id = a.next_id();
        a.dropped_indexes.insert(index.name.clone());
        a.new_indexes.push(alter::NewIndex {
            id,
            name: db.t("by_sum"),
            columns: vec![ColumnRef::Existing("amount".into())],
            descending: Default::default(),
            unique: false,
            method: index.method.clone(),
            condition: None,
            replaces: Some(index.name.clone()),
            key: false,
            drops_first: Vec::new(),
        });
    });
    make(db, &changes.await).await;
    let s = read().await;
    let named: Vec<_> = s.indexes.iter().filter(|i| i.covers == ["amount"]).map(|i| &i.name).collect();
    assert_eq!(named, [&db.t("by_sum")], "{kind:?}");
    match kind {
        Kind::Mysql | Kind::Mariadb => assert!(s.ddl.contains("COMMENT 'by amount'"), "{}", s.ddl),
        Kind::Clickhouse => assert!(s.ddl.contains("TYPE set(9)"), "{}", s.ddl),
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb => {}
    }
}

/// The index MySQL and MariaDB build for a foreign key by themselves.
fn extra(kind: Kind) -> &'static str {
    match kind {
        Kind::Mysql | Kind::Mariadb => " [person]",
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => "",
    }
}

/// One that can't be made undoes the rows and what came before it, where the database can;
/// MySQL and MariaDB can't, and what landed is said.
async fn a_schema_change_that_fails_keeps_what_it_can(db: &Db) {
    db.people(3).await;
    let make_other = format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, name VARCHAR(20)){}",
        db.q("other"),
        db.kind.table_options()
    );
    db.exec(&make_other).await;
    db.exec(&format!("INSERT INTO {} VALUES (1, 'as it was')", db.q("other"))).await;
    // note has NULLs, so it can't be made NOT NULL. On ClickHouse it can, with something else in
    // their place, but not a number: "note 1" is none. The row's another table's, as DuckDB won't
    // have both of one in a commit.
    let mut changes = altered(db, "people", |a| {
        column_of(db, a, "more", "INTEGER", true, None);
        match db.kind {
            Kind::Clickhouse => _ = a.retyped.insert("note".into(), "Int32".into()),
            _ => _ = a.nullable.insert("note".into(), false),
        }
    })
    .await;
    let info = db.table("other").await;
    let shape = db.shape(&info).await;
    let rows = browse::page(&db.session, &info.table, &shape, 0, 10, None).await.unwrap();
    let key = shape.row_key(db.d(), &rows[0]).unwrap();
    changes.stage(&info, &shape, key, 1, Some("as it was".into()), Some("landed".into()));
    let (edits, runs) = runs(db, &changes);
    let failed = write::commit(&db.session, &edits, &runs).await.unwrap_err();
    assert!(!failed.failure.broken, "{:?}: {:?}", db.kind, failed.failure);
    // For the rows, as each says it, and not for how it was asked.
    let said = &failed.failure.message;
    let clickhouse = db.kind == Kind::Clickhouse && said.contains("note is Nullable(String) again");
    let of_rows = said.contains("null") || said.contains("NULL") || said.contains("'note' at row");
    assert!(of_rows || clickhouse, "{said}");
    let undone = db.session.can().roll_back_schema_changes;
    assert_eq!(failed.edits_landed, !undone, "{:?}", db.kind);
    let name = db.one(&format!("SELECT name FROM {}", db.q("other"))).await;
    assert_eq!(name.as_deref(), Some(if undone { "as it was" } else { "landed" }), "{:?}", db.kind);
    let now = made_of(db, "people").await;
    assert_eq!(now.contains("more"), !undone, "{:?}: {now}", db.kind);
    // And the next commit goes as any would.
    make(
        db,
        &altered(db, "people", |a| {
            a.renamed.insert("score".into(), "points".into());
        })
        .await,
    )
    .await;
    assert!(made_of(db, "people").await.contains("points"), "{:?}", db.kind);
}

/// NOT NULL and nothing else, on a column with no default: it has none after either, so a row
/// without it is refused; and NULL is let in again. One written with `DEFAULT NULL`, too.
async fn a_column_with_no_default_is_made_not_null_and_back(db: &Db) {
    let kind = db.kind;
    let t = db.q("plain");
    let own = "id INTEGER PRIMARY KEY, name VARCHAR(20), size INTEGER DEFAULT NULL";
    db.exec(&format!("CREATE TABLE {t} ({own}){}", kind.table_options())).await;
    db.exec(&format!("INSERT INTO {t} VALUES (1, 'a', 10)")).await;
    let set = async |allows: bool| {
        let changes = altered(db, "plain", |a| {
            for c in ["name", "size"] {
                a.nullable.insert(c.into(), allows);
            }
        });
        make(db, &changes.await).await;
    };
    set(false).await;
    assert_eq!(made_of(db, "plain").await, "id! name! size!", "{kind:?}");
    let s = structure::structure(&db.session, &db.table("plain").await.table).await.unwrap();
    assert_eq!(s.columns[1].default, None, "{kind:?}");
    // ClickHouse has '' and 0 where nothing's given, and refuses none.
    let refuses = kind != Kind::Clickhouse;
    for bad in ["(id, name) VALUES (2, 'b')", "(id, size) VALUES (2, 20)", "VALUES (2, NULL, 20)"]
        .iter()
        .filter(|_| refuses)
    {
        assert!(db.try_exec(&format!("INSERT INTO {t} {bad}")).await.is_err(), "{kind:?}: {bad} went in");
    }
    db.exec(&format!("INSERT INTO {t} VALUES (2, 'b', 20)")).await;
    set(true).await;
    assert_eq!(made_of(db, "plain").await, "id! name size", "{kind:?}");
    db.exec(&format!("INSERT INTO {t} (id) VALUES (3)")).await;
    let rows = db.rows(&format!("SELECT id, name, size FROM {t} ORDER BY id")).await;
    let none = vec![Some("3".to_owned()), None, None];
    assert_eq!(rows, [some(&["1", "a", "10"]), some(&["2", "b", "20"]), none], "{kind:?}");
}

/// A table of two rows, a1 b1 c1 and a2 b2 c2, with an index and a unique one on b where the
/// database changes columns with those there (DuckDB doesn't).
async fn lettered(db: &Db, name: &str) {
    let t = db.q(name);
    let own = "id INTEGER PRIMARY KEY, a VARCHAR(20), b VARCHAR(20), c VARCHAR(20)";
    db.exec(&format!("CREATE TABLE {t} ({own}){}", db.kind.table_options())).await;
    db.exec(&format!("INSERT INTO {t} VALUES (1, 'a1', 'b1', 'c1'), (2, 'a2', 'b2', 'c2')")).await;
    if db.kind != Kind::Duckdb {
        let how = if db.kind == Kind::Clickhouse { " TYPE bloom_filter" } else { "" };
        db.exec(&format!("CREATE INDEX {} ON {t} (b){how}", db.q(&format!("{name}_plain")))).await;
        if db.kind != Kind::Clickhouse {
            db.exec(&format!("CREATE UNIQUE INDEX {} ON {t} (b)", db.q(&format!("{name}_once")))).await;
        }
    }
}

/// A column takes the name of one that's dropped or renamed in the same commit: what was in
/// the old one is gone with it or kept under its other name, never found in the new one, and
/// its indexes go where it goes.
async fn a_name_let_go_of_is_taken_in_the_same_commit(db: &Db) {
    let kind = db.kind;
    let existing = |name: &str| ColumnRef::Existing(name.to_owned());
    // An index on the new column: DuckDB makes one once the old column is gone. ClickHouse has
    // none that's unique.
    let on_b = |indexes: &'static str| match kind {
        Kind::Duckdb => "",
        Kind::Clickhouse => indexes.split_inclusive(']').nth(1).unwrap(),
        _ => indexes,
    };
    let read = async |name: &str, columns: &str| {
        let rows = db.rows(&format!("SELECT {columns} FROM {} ORDER BY id", db.q(name))).await;
        let line = |row: Vec<Option<String>>| {
            row.into_iter().map(|v| v.unwrap_or("-".into())).collect::<Vec<_>>().join(" ")
        };
        rows.into_iter().map(line).collect::<Vec<_>>().join(", ")
    };

    // One dropped, one added: another type, and an index of its own.
    lettered(db, "gone").await;
    let changes = altered(db, "gone", |a| {
        a.dropped.insert("b".into());
        let b = column_of(db, a, "b", "INTEGER", false, Some("7"));
        index_on(a, vec![ColumnRef::Added(b), existing("a")], false);
    });
    make(db, &changes.await).await;
    assert_eq!(made_of(db, "gone").await, "id! a c b! [b a]", "{kind:?}");
    assert_eq!(read("gone", "id, a, b, c").await, "1 a1 7 c1, 2 a2 7 c2", "{kind:?}");
    assert!(db.try_exec(&format!("INSERT INTO {} (id, b) VALUES (3, 7)", db.q("gone"))).await.is_ok());

    // One renamed, one added: the old values stay under the other name, with its indexes.
    lettered(db, "moved").await;
    let changes = altered(db, "moved", |a| {
        a.renamed.insert("b".into(), "old".into());
        column_of(db, a, "b", "INTEGER", true, None);
    });
    make(db, &changes.await).await;
    let now = format!("id! a old c b{}", on_b(" [old!] [old]"));
    assert_eq!(made_of(db, "moved").await, now, "{kind:?}");
    assert_eq!(read("moved", "id, a, old, c, b").await, "1 a1 b1 c1 -, 2 a2 b2 c2 -", "{kind:?}");

    // One renamed to a dropped one's name, and one added by the name it had.
    lettered(db, "onto").await;
    let changes = altered(db, "onto", |a| {
        a.dropped.insert("b".into());
        a.renamed.insert("a".into(), "b".into());
        column_of(db, a, "a", "VARCHAR(9)", true, Some("'new'"));
    });
    make(db, &changes.await).await;
    assert_eq!(made_of(db, "onto").await, "id! b c a", "{kind:?}");
    assert_eq!(read("onto", "id, a, b, c").await, "1 new a1 c1, 2 new a2 c2", "{kind:?}");

    // A chain, each to the next one's name.
    lettered(db, "chain").await;
    let changes = altered(db, "chain", |a| {
        for (from, to) in [("a", "b"), ("b", "c"), ("c", "d")] {
            a.renamed.insert(from.into(), to.into());
        }
        column_of(db, a, "a", "INTEGER", true, Some("0"));
    });
    make(db, &changes.await).await;
    let now = format!("id! b c d a{}", on_b(" [c!] [c]"));
    assert_eq!(made_of(db, "chain").await, now, "{kind:?}");
    assert_eq!(read("chain", "a, b, c, d").await, "0 a1 b1 c1, 0 a2 b2 c2", "{kind:?}");

    // With another column's type changed, which rebuilds a SQLite table.
    lettered(db, "typed").await;
    let changes = altered(db, "typed", |a| {
        a.dropped.insert("b".into());
        column_of(db, a, "b", "INTEGER", false, Some("7"));
        a.renamed.insert("a".into(), "first".into());
        a.retyped.insert("a".into(), typed(db, "VARCHAR(40)", true));
        a.nullable.insert("c".into(), false);
        a.defaults.insert("c".into(), Some("'x'".into()));
        column_of(db, a, "a", "INTEGER", true, None);
    });
    make(db, &changes.await).await;
    assert_eq!(made_of(db, "typed").await, "id! first c! b! a", "{kind:?}");
    assert_eq!(read("typed", "id, first, a, b, c").await, "1 a1 - 7 c1, 2 a2 - 7 c2", "{kind:?}");

    // With a check that's about the old column alone, which goes with it. SQLite and DuckDB
    // drop no column a check names, and the app says so beforehand.
    if !matches!(kind, Kind::Sqlite | Kind::Duckdb) {
        lettered(db, "checked").await;
        let check = |name: &str, says: &str| {
            format!("ALTER TABLE {} ADD CONSTRAINT {} CHECK ({says})", db.q("checked"), db.q(name))
        };
        db.exec(&check("own_check", "b <> ''")).await;
        db.exec(&check("other_check", "a <> ''")).await;
        let changes = altered(db, "checked", |a| {
            a.dropped.insert("b".into());
            column_of(db, a, "b", "INTEGER", true, Some("7"));
        });
        make(db, &changes.await).await;
        let s = structure::structure(&db.session, &db.table("checked").await.table).await.unwrap();
        let left: Vec<_> = s.checks.iter().filter_map(|c| c.name.clone()).collect();
        assert_eq!(left, [db.t("other_check")], "{kind:?}");
        assert_eq!(read("checked", "id, a, b, c").await, "1 a1 7 c1, 2 a2 7 c2", "{kind:?}");
    }

    // A view that names it reads the new one, where the database lets a column go from under
    // a view (the app says so beforehand).
    if matches!(kind, Kind::Mysql | Kind::Mariadb | Kind::Duckdb | Kind::Clickhouse) {
        lettered(db, "seen").await;
        let view = db.q("seen_view");
        db.exec(&format!("CREATE VIEW {view} AS SELECT id, b FROM {}", db.q("seen"))).await;
        let changes = altered(db, "seen", |a| {
            a.dropped.insert("b".into());
            column_of(db, a, "b", "INTEGER", true, Some("7"));
        });
        let changes = changes.await;
        let said = changes.schema(db.d(), db.session.can()).remove(0).troubles;
        let says = |t: &alter::Trouble| t.text.ends_with("so it will use the column that takes the name.");
        assert!(said.iter().any(|t| !t.block && says(t)), "{kind:?}: {said:?}");
        make(db, &changes).await;
        assert_eq!(read("seen_view", "id, b").await, "1 7, 2 7", "{kind:?}");
    }

    // The only column there is.
    db.exec(&format!("CREATE TABLE {} (b VARCHAR(20)){}", db.q("only"), kind.table_options())).await;
    db.exec(&format!("INSERT INTO {} VALUES ('b1'), ('b2')", db.q("only"))).await;
    let changes = altered(db, "only", |a| {
        a.dropped.insert("b".into());
        column_of(db, a, "b", "INTEGER", true, Some("5"));
    })
    .await;
    if kind == Kind::Clickhouse {
        // It takes no rows without a column that was there, and that's said beforehand.
        let said = changes.schema(db.d(), db.session.can()).remove(0).troubles;
        assert!(said.iter().any(|t| t.block && t.text.contains("needs one of them to stay")), "{said:?}");
        return;
    }
    make(db, &changes).await;
    assert_eq!(made_of(db, "only").await, "b", "{kind:?}");
    let rows = db.rows(&format!("SELECT b FROM {}", db.q("only"))).await;
    assert_eq!(column(&rows, 0), some(&["5", "5"]), "{kind:?}: its rows are all there");
}

/// Two indexes on a column, and two checks of one, neither with a name typed, are given one each
/// (2026-12-30): they were both given the same, and the commit was refused.
async fn what_s_added_without_a_name_is_named_apart(db: &Db) {
    let kind = db.kind;
    lettered(db, "twice").await;
    let checks = db.session.can().change_constraints;
    let changes = altered(db, "twice", |a| {
        for _ in 0..2 {
            index_on(a, vec![ColumnRef::Existing("a".into())], false);
        }
        for says in ["a <> 'x'", "a <> 'y'"].iter().filter(|_| checks) {
            let id = a.next_id();
            let (name, expression) = (String::new(), says.to_string());
            a.new_checks.push(alter::NewCheck { id, name, expression, replaces: None });
        }
    });
    make(db, &changes.await).await;
    let s = structure::structure(&db.session, &db.table("twice").await.table).await.unwrap();
    let mut names: Vec<_> = s.indexes.iter().filter(|i| i.covers == ["a"]).map(|i| i.name.clone()).collect();
    names.sort();
    let of = |name: &str| format!("{}_a_{name}", db.t("twice"));
    assert_eq!(names, [of("idx"), of("idx1")], "{kind:?}");
    if checks {
        let mut names: Vec<_> = s.checks.iter().filter_map(|c| c.name.clone()).collect();
        names.sort();
        assert_eq!(names, [of("check"), of("check1")], "{kind:?}");
    }
}

/// The commit fails after the name's taken: the old column still has all it had, by its own
/// name where the whole commit is undone, and set aside where it isn't (MySQL, MariaDB). What's
/// left there is about the same columns as before, and finishes once what stopped it is gone.
async fn a_name_taken_in_a_commit_that_fails_loses_nothing(db: &Db) {
    let kind = db.kind;
    lettered(db, "gone").await;
    let t = db.q("gone");
    db.exec(&format!("UPDATE {t} SET c = NULL WHERE id = 2")).await;
    let info = db.table("gone").await;
    // c has a NULL, so it can't be made NOT NULL.
    let mut changes = altered(db, "gone", |a| {
        a.dropped.insert("b".into());
        column_of(db, a, "b", "INTEGER", true, Some("7"));
        a.nullable.insert("c".into(), false);
        a.defaults.insert("c".into(), Some("'x'".into()));
    })
    .await;
    let plan = changes.schema(db.d(), db.session.can()).remove(0).plan.unwrap();
    let (_, runs_) = runs(db, &changes);
    let failed = write::commit(&db.session, &[], &runs_).await.unwrap_err();
    let undone = db.session.can().roll_back_schema_changes;
    let kept = if undone { "b" } else { "b_ottosql_old" };
    let rows = db.rows(&format!("SELECT {kept} FROM {t} ORDER BY id")).await;
    assert_eq!(column(&rows, 0), some(&["b1", "b2"]), "{kind:?}: {:?}", failed.failure);
    if undone {
        let now = made_of(db, "gone").await;
        assert!(now.starts_with("id! a b c") && !now.contains("ottosql"), "{kind:?}: {now}");
        return;
    }
    assert_eq!(failed.schema_landed, [1], "{kind:?}");
    // Stopped by the row with the NULL, as each server says it.
    let said = &failed.failure.message;
    assert!(said.contains("NULL") || said.contains("'c' at row 2"), "{kind:?}: {said}");
    let now = structure::structure(&db.session, &info.table).await.unwrap();
    changes.landed(&info.table, &plan.steps[..1], &[], Some(std::sync::Arc::new(now)));
    let left = changes.schema(db.d(), db.session.can()).remove(0).plan.unwrap();
    let left: Vec<_> = left.steps.into_iter().map(|s| s.change).collect();
    let rest: Vec<_> = plan.steps[1..].iter().map(|s| s.change.clone()).collect();
    let dropped = alter::Change::Dropped("b_ottosql_old".into());
    assert_eq!(left.last(), Some(&Some(dropped)), "{kind:?}");
    assert_eq!(left[..left.len() - 1], rest[..rest.len() - 1], "{kind:?}: and c's change");
    db.exec(&format!("UPDATE {t} SET c = 'c2' WHERE id = 2")).await;
    db.exec(&format!("UPDATE {t} SET b = 70 WHERE id = 2")).await;
    make(db, &changes).await;
    assert_eq!(made_of(db, "gone").await, "id! a c! b", "{kind:?}");
    let rows = db.rows(&format!("SELECT b FROM {t} ORDER BY id")).await;
    assert_eq!(column(&rows, 0), some(&["7", "70"]), "{kind:?}: it's the old column that went");
}

// ---------------------------------------------------------------- query tabs

async fn query_tabs_give_text_and_count_changes(db: &Db) {
    db.people(5).await;
    let mut console = db.session.console().await.unwrap();
    let sql = format!("SELECT id, name, note FROM {} WHERE id <= 2 ORDER BY id", db.q("people"));
    let outcome =
        query::run(&mut console, &sql, None).await.unwrap_or_else(|e| panic!("{:?}: {e:?}", db.kind));
    assert_eq!(outcome.columns, ["id", "name", "note"], "{:?}", db.kind);
    assert_eq!(outcome.types.len(), 3, "{:?}", db.kind);
    let want: Texts = vec![some(&["1", "p01", "note 1"]), vec![Some("2".into()), Some("p02".into()), None]];
    assert_eq!(texts(&outcome.rows), want, "{:?}", db.kind);
    assert_eq!(outcome.total, 2, "{:?}", db.kind);

    // Only the rows asked for are kept; all are counted.
    let all = format!("SELECT * FROM {} ORDER BY id", db.q("people"));
    let outcome = query::run(&mut console, &all, Some(2)).await.unwrap();
    assert_eq!((outcome.rows.len(), outcome.total), (2, 5), "{:?}", db.kind);

    let update = db.update(&db.q("people"), "note = 'seen'", "id <= 3");
    let outcome = query::run(&mut console, &update, None).await.unwrap();
    // ClickHouse counts only the rows that go in.
    let says = |n: u64| if db.kind == Kind::Clickhouse { 0 } else { n };
    assert_eq!(outcome.affected, says(3), "{:?}", db.kind);
    assert!(outcome.columns.is_empty(), "{:?}", db.kind);
    let seen = format!("SELECT count(*) FROM {} WHERE note = 'seen'", db.q("people"));
    assert_eq!(db.one(&seen).await.as_deref(), Some("3"), "{:?}", db.kind);
    let delete = format!("DELETE FROM {} WHERE id = 5", db.q("people"));
    assert_eq!(query::run(&mut console, &delete, None).await.unwrap().affected, says(1), "{:?}", db.kind);
    let insert = format!("INSERT INTO {} (id, name) VALUES (6, 'a'), (7, 'b')", db.q("people"));
    assert_eq!(query::run(&mut console, &insert, None).await.unwrap().affected, 2, "{:?}", db.kind);
    let delete = format!("DELETE FROM {} WHERE id > 5", db.q("people"));
    query::run(&mut console, &delete, None).await.unwrap();
    console.discard();
    assert_eq!(db.count("people").await, 4, "{:?}", db.kind);
}

/// A result as columns, then rows; `None` for one with no rows and no columns known.
type Told = Option<(Vec<String>, Texts)>;

fn results(outcome: &query::Outcome) -> Vec<Told> {
    let told = |o: &query::Outcome| match (o.no_rows, o.columns.is_empty()) {
        (false, true) => panic!("not a result: {o:?}"),
        (true, _) => {
            assert!(o.columns.is_empty() && o.total == 0, "{o:?}");
            None
        }
        (false, false) => {
            assert_eq!(o.types.len(), o.columns.len(), "{o:?}");
            assert_eq!(o.total, o.rows.len() as u64, "{o:?}");
            Some((o.columns.clone(), texts(&o.rows)))
        }
    };
    std::iter::once(outcome).chain(&outcome.more).map(told).collect()
}

/// Until 26 Dec 2026 a procedure's second result was put under the first one's columns
/// (ISSUES-OTHERS.md, 4).
async fn each_result_of_a_procedure_keeps_its_own_columns(db: &Db) {
    let kind = db.kind;
    // One statement, one result, whatever the database.
    let one = db.try_exec("SELECT 1 AS a, 'x' AS b").await.unwrap();
    assert!(one.more.is_empty() && one.left_out == 0 && !one.no_rows, "{kind:?}: {one:?}");
    match kind {
        Kind::Mysql | Kind::Mariadb => {}
        // A PostgreSQL procedure gives its INOUT arguments, one row; the others have none.
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => return,
    }
    let made = db.people(3).await;
    let (procedure, people) = (db.q("several"), db.q("people"));
    assert_eq!(made.table.name, db.t("people"));
    let put = async |body: &str| {
        db.exec(&format!("DROP PROCEDURE IF EXISTS {procedure}")).await;
        db.exec(&format!("CREATE PROCEDURE {procedure}() BEGIN {body} END")).await;
    };
    let call = format!("CALL {procedure}()");
    let some_rows = |columns: &[&str], rows: &[&[&str]]| {
        let columns = columns.iter().map(|c| (*c).to_owned()).collect();
        Some((columns, rows.iter().map(|row| some(row)).collect()))
    };

    // More columns than the first, fewer, and other types; an empty one where it came.
    put(&format!(
        "SELECT id, name FROM {people} WHERE id < 3 ORDER BY id; \
         SELECT count(*) AS n FROM {people}; \
         SELECT id FROM {people} WHERE id > 99; \
         SELECT 'a' AS x, 2 AS y, 3.50 AS z;"
    ))
    .await;
    let out = db.try_exec(&call).await.unwrap();
    let want = [
        some_rows(&["id", "name"], &[&["1", "p01"], &["2", "p02"]]),
        some_rows(&["n"], &[&["3"]]),
        None,
        some_rows(&["x", "y", "z"], &[&["a", "2", "3.50"]]),
    ];
    assert_eq!(results(&out), want, "{kind:?}");
    assert_ne!(out.types, out.more[2].types, "{kind:?}: each with its own types");

    // Two alike stay two, and an empty one is there first or last, or alone.
    let empty = format!("SELECT id FROM {people} WHERE id > 99;");
    for (body, want) in [
        ("SELECT 1 AS a; SELECT 1 AS a;".to_owned(), vec![true, true]),
        (format!("{empty} SELECT 1 AS a;"), vec![false, true]),
        (format!("SELECT 1 AS a; {empty}"), vec![true, false]),
        (empty.clone(), vec![false]),
        ("SELECT 1 AS a;".to_owned(), vec![true]),
    ] {
        put(&body).await;
        let out = db.try_exec(&call).await.unwrap();
        let rows: Vec<bool> = results(&out).iter().map(Option::is_some).collect();
        assert_eq!(rows, want, "{kind:?}: {body}");
    }

    // What it changes isn't a result, before one, after one or alone.
    let change = format!("UPDATE {people} SET note = CONCAT(id, '!', RAND());");
    put(&format!("{change} SELECT 1 AS a; {change}")).await;
    let out = db.try_exec(&call).await.unwrap();
    assert_eq!(results(&out), [some_rows(&["a"], &[&["1"]])], "{kind:?}");
    put(&change).await;
    let out = db.try_exec(&call).await.unwrap();
    assert!(out.columns.is_empty() && !out.no_rows && out.more.is_empty(), "{kind:?}: {out:?}");
    assert_eq!(out.affected, 3, "{kind:?}");

    // The row limit is each one's own.
    put(&format!("SELECT id FROM {people}; SELECT name FROM {people};")).await;
    let out = query::run(&mut *db.admin.lock().await, &call, Some(2)).await.unwrap();
    for one in [&out, &out.more[0]] {
        assert_eq!((one.rows.len(), one.total), (2, 3), "{kind:?}");
    }

    // One that selects in a loop: the first are kept, the rest counted.
    let many = query::MOST_RESULTS + 20;
    put(&format!("DECLARE i INT DEFAULT 0; WHILE i < {many} DO SET i = i + 1; SELECT i; END WHILE;")).await;
    let out = db.try_exec(&call).await.unwrap();
    assert_eq!((out.more.len() + 1, out.left_out), (query::MOST_RESULTS, 20), "{kind:?}");
    assert_eq!(out.more.last().unwrap().rows[0][0].as_deref(), Some("100"), "{kind:?}");

    // One that fails after a result has failed.
    put("SELECT 1 AS a; SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'enough';").await;
    let failed = db.try_exec(&call).await.unwrap_err();
    assert!(failed.failure.message.contains("enough"), "{kind:?}: {failed:?}");
    // And the connection's fit for the next statement.
    assert_eq!(db.count("people").await, 3, "{kind:?}");
    db.exec(&format!("DROP PROCEDURE {procedure}")).await;
}

/// `sql` pasted into a new query tab, and all of it run.
fn paste_and_run_all(app: &mut common::WorkspaceApp, sql: &str) {
    use egui::{Event, Key, Modifiers};
    use egui_kittest::kittest::Queryable;
    app.key_press_modifiers(Modifiers::COMMAND, Key::T);
    app.run_ok();
    app.get_by_label("SQL editor").focus();
    app.run_ok();
    app.event(Event::Paste(sql.to_owned()));
    app.run_ok();
    app.key_press(Key::Escape);
    app.key_press_modifiers(Modifiers::COMMAND | Modifiers::SHIFT, Key::Enter);
    app.run_ok();
}

/// With the characters nobody can see that come with it, which each server but DuckDB took for
/// part of a name; and a whole WHERE clause in the bar (until 27 Dec 2026; ISSUES-OTHERS.md, 17
/// and 18).
async fn sql_pasted_from_a_web_page_runs(db: &Db) {
    use egui::{Event, Key, Role};
    use egui_kittest::kittest::Queryable;
    db.people(3).await;
    let (kind, people, table) = (db.kind, db.q("people"), db.t("people"));
    let update = match kind {
        Kind::Clickhouse => format!("ALTER\u{a0}TABLE {people}\u{3000}UPDATE note"),
        Kind::Sqlite | Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Duckdb => {
            format!("UPDATE\u{a0}{people}\u{3000}SET note")
        }
    };
    let sql = format!(
        "\u{feff}{update}\u{200b} = 'a\u{a0}b'\u{202f}WHERE\u{8} id = 2;\u{a0}\n\
         --\u{a0}it's done\nDELETE\u{a0}FROM {people} WHERE id\u{a0}= 3"
    );
    in_a_window(db, move |app| {
        let drew = |a: &common::WorkspaceApp, what: &str| {
            common::painted(a).iter().any(|(text, ..)| text.contains(what))
        };
        only_in_the_list(app, &table);
        common::wait_until(app, "the table", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &table).is_some()
        });
        paste_and_run_all(app, &sql);
        common::wait_until(app, "it to have run", |a| {
            assert!(!drew(a, "Failed"), "{kind:?}: {:?}", common::painted(a));
            drew(a, "2 statements · ")
        });

        common::double_click(app, Role::ListBoxOption, &table);
        common::wait_until(app, "its rows", |a| a.state().stats().cache.rows == 2);
        app.get_by_role_and_label(Role::Button, "Where").click();
        app.run_ok();
        app.get_by_role_and_label(Role::TextInput, "WHERE").focus();
        app.run_ok();
        app.event(Event::Paste("WHERE\u{a0}id = 1;".into()));
        app.key_press(Key::Enter);
        app.run_ok();
        common::wait_until(app, "its one row", |a| {
            let stats = a.state().stats();
            !stats.waiting && stats.rows == 1
        });
    })
    .await;
    let rows = db.rows(&format!("SELECT id, note FROM {people} ORDER BY id")).await;
    assert_eq!(rows, [some(&["1", "note 1"]), some(&["2", "a\u{a0}b"])], "{kind:?}");
}

/// mysqldump and mariadb-dump write a view, a trigger and the settings around them in
/// `/*!50001 … */`, which MySQL and MariaDB run and the others take for a comment, as each says
/// here. Until 26 Dec 2026 a query tab left them out (ISSUES-OTHERS.md, 6).
async fn a_dump_s_version_comments_run_where_they_are_sql(db: &Db) {
    let kind = db.kind;
    db.people(2).await;
    let (people, view, trigger) = (db.q("people"), db.q("named"), db.q("noted"));
    // As they come, but for the DELIMITER lines and DEFINER, which is whoever made it.
    let dump = format!(
        "/*M!999999\\- enable the sandbox mode */ \n\
         -- A dump\n\n\
         /*!40101 SET @OLD_CHARACTER_SET_CLIENT=@@CHARACTER_SET_CLIENT */;\n\
         /*!40101 SET NAMES utf8mb4 */;\n\
         /*!40000 ALTER TABLE {people} DISABLE KEYS */;\n\
         INSERT INTO {people} (id, name) VALUES (3,'p03');\n\
         /*!40000 ALTER TABLE {people} ENABLE KEYS */;\n\
         /*!50003 CREATE*/ /*!50003 TRIGGER {trigger} BEFORE INSERT ON {people} FOR EACH ROW BEGIN\n\
           SET NEW.note = 'by the trigger;';\n\
           IF NEW.score IS NULL THEN SET NEW.score = 7; END IF;\n\
         END */;\n\
         /*!50001 CREATE ALGORITHM=UNDEFINED */\n\
         /*!50013 SQL SECURITY DEFINER */\n\
         /*!50001 VIEW {view} AS select name AS name from {people} */;\n\
         INSERT INTO {people} (id, name) VALUES (4,'p04');\n\
         /*!40101 SET CHARACTER_SET_CLIENT=@OLD_CHARACTER_SET_CLIENT */;\n\
         -- Dump completed\n"
    );
    let runs = match kind {
        Kind::Mysql | Kind::Mariadb => true,
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => false,
    };
    let done = if runs { "9 statements" } else { "2 statements" };
    in_a_window(db, move |app| {
        paste_and_run_all(app, &dump);
        common::wait_until(app, "the dump to have run", |a| {
            let said = |what: &str| common::painted(a).iter().any(|(text, ..)| text.contains(what));
            assert!(!said("Failed"), "{kind:?}: {:?}", common::painted(a));
            said(&format!("{done} · "))
        });
    })
    .await;
    let made = db.own_tables().await.iter().any(|t| t.table.name == db.t("named"));
    assert_eq!(made, runs, "{kind:?}: the view");
    let rows = db.rows(&format!("SELECT id, note, score FROM {people} WHERE id > 2 ORDER BY id")).await;
    let plain = |id: &str| vec![Some(id.to_owned()), None, None];
    let fourth = match kind {
        Kind::Mysql | Kind::Mariadb => some(&["4", "by the trigger;", "7.00"]),
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => plain("4"),
    };
    assert_eq!(rows, [plain("3"), fourth], "{kind:?}");
    if runs {
        let names = db.rows(&format!("SELECT name FROM {view} ORDER BY name")).await;
        assert_eq!(column(&names, 0), some(&["p01", "p02", "p03", "p04"]), "{kind:?}");
    }

    // Two statements in one are sent as they are, and the server refuses both, not the second;
    // MariaDB before 10.6 has run the first by then.
    let two = format!("/*! DELETE FROM {people} WHERE id = 1; DELETE FROM {people} WHERE id = 2 */");
    let whole: Vec<&str> =
        ottosql::editor::sql::statements(&two, db.d()).into_iter().map(|r| &two[r]).collect();
    match kind {
        Kind::Mysql | Kind::Mariadb => {
            assert_eq!(whole, [two.as_str()], "{kind:?}");
            assert!(db.try_exec(&two).await.is_err(), "{kind:?}: it ran");
        }
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => {
            assert!(whole.is_empty(), "{kind:?}");
        }
    }
    let left = if db.mariadb_before([10, 6]) { 3 } else { 4 };
    assert_eq!(db.count("people").await, left, "{kind:?}");

    // Each way of writing one runs, or not, as the server says itself.
    let comes = async |sql: &str| match db.try_exec(sql).await {
        Ok(out) => texts(&out.rows).into_iter().next().and_then(|row| row.into_iter().next()).flatten(),
        Err(e) => panic!("{kind:?}: {sql}: {e:?}"),
    };
    let sums = [
        ("SELECT 1 /*! + 1 */", [Some("2"), Some("2")]),
        ("SELECT 1 /*!40000 + 1 */", [Some("2"), Some("2")]),
        ("SELECT 1 /*!99999 + 1 */", [Some("1"), Some("1")]),
        ("SELECT 1 /*M! + 1 */", [Some("1"), Some("2")]),
        ("SELECT 1 /*M!100100 + 1 */", [Some("1"), Some("2")]),
        ("SELECT 1 /*M!999999\\- + 1 */", [Some("1"), Some("1")]),
        ("SELECT 1 /*!99999 ' */ + 41 /* ' */", [Some("42"), Some("42")]),
        ("SELECT 1 /*!40000 + /* one */ 1 */", [Some("2"), Some("2")]),
    ];
    for (sql, [mysql, mariadb]) in sums {
        let want = match kind {
            Kind::Mysql => mysql,
            Kind::Mariadb => mariadb,
            Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse if sql.contains("41") => {
                Some("42")
            }
            // A comment in a comment ends both there.
            Kind::Sqlite if sql.contains("/* one") => continue,
            Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => Some("1"),
        };
        assert_eq!(comes(sql).await.as_deref(), want, "{kind:?}: {sql}");
    }
}

/// On Prod a run that writes asks first (QRY-8), and what a version comment writes is written.
async fn prod_asks_before_a_write_in_a_version_comment(db: &Db) {
    use egui_kittest::kittest::Queryable;
    let kind = db.kind;
    db.people(3).await;
    let people = db.q("people");
    let hidden = match kind {
        Kind::Mysql | Kind::Mariadb => vec![
            format!("/*!50000 DELETE FROM {people} WHERE id = 1 */"),
            format!("/*! DELETE */ FROM {people} WHERE id = 2"),
            // No server runs this one's comment: what's after it writes all the same.
            format!("/*!99999 ' */ DELETE FROM {people} WHERE id = 3 /* ' */"),
        ],
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => {
            vec![format!("/*!50000 why */ DELETE FROM {people} WHERE id = 1")]
        }
    };
    let changed = db.changed(1);
    let (all, only) = (hidden.len() as u64, format!("SELECT 1 /*!50000 */; /* DELETE FROM {people} */"));
    in_a_window_on(db, Environment::Prod, move |app| {
        // What only reads runs unasked.
        paste_and_run_all(app, &only);
        common::wait_until(app, "it to have run", |a| {
            a.query_by_role_and_label(egui::Role::Grid, "Query results").is_some()
        });
        for sql in hidden {
            paste_and_run_all(app, &sql);
            assert!(app.query_by_label_contains("Run this on").is_some(), "{kind:?}: {sql} ran unasked");
            app.get_by_label("Run").click();
            common::wait_for(app, &changed);
        }
    })
    .await;
    assert_eq!(db.count("people").await, 3 - all, "{kind:?}");
}

/// `DELIMITER $$` is for MySQL's and MariaDB's clients, and in every script made for them that has
/// a routine or a trigger. Until 27 Dec 2026 a query tab sent the line to the server, which refused
/// it (QRY-10). The other databases have no such line, and say so.
async fn a_script_s_delimiter_lines_say_where_its_bodies_end(db: &Db) {
    let kind = db.kind;
    db.people(2).await;
    let (people, procedure, trigger) = (db.q("people"), db.q("filled"), db.q("scored"));
    let script = format!(
        "-- Two bodies, and a call before the line back\n\
         DELIMITER $$\n\
         DROP PROCEDURE IF EXISTS {procedure};\n\
         CREATE PROCEDURE {procedure}(IN many INT)\n\
         BEGIN\n\
           DECLARE i INT DEFAULT 0;\n\
           WHILE i < many DO\n\
             INSERT INTO {people} (id, name) VALUES (10 + i, 'a$$b;c');\n\
             SET i = i + 1;\n\
           END WHILE;\n\
         END$$\n\n\
         CREATE TRIGGER {trigger} BEFORE INSERT ON {people} FOR EACH ROW\n\
         IF NEW.score IS NULL THEN\n\
           SET NEW.score = 7;\n\
           SET NEW.note = 'by the trigger';\n\
         END IF$$\n\
         CALL {procedure}(2);\n\
         DELIMITER ;\n\
         INSERT INTO {people} (id, name) VALUES (20, 'last');\n\
         DROP PROCEDURE {procedure};\n"
    );
    let plain = format!("DELIMITER ;;\nINSERT INTO {people} (id, name) VALUES (20, 'last');\n");
    let (sql, said) = match kind {
        Kind::Mysql | Kind::Mariadb => (script, "6 statements · "),
        // The line's their server's to refuse, and what's after it isn't run.
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => {
            (plain, "0 of 2 ran · stopped at line 1")
        }
    };
    in_a_window(db, move |app| {
        paste_and_run_all(app, &sql);
        common::wait_until(app, "the script to have run", |a| {
            let painted = common::painted(a);
            let ran = painted.iter().any(|(text, ..)| text.contains(said));
            let stopped = painted.iter().any(|(text, ..)| text.contains("stopped at"));
            assert!(ran || !stopped, "{kind:?}: {painted:?}");
            ran
        });
    })
    .await;
    let rows = db.rows(&format!("SELECT id, name, score, note FROM {people} WHERE id > 2 ORDER BY id")).await;
    match kind {
        Kind::Mysql | Kind::Mariadb => {
            let row = |id, name| some(&[id, name, "7.00", "by the trigger"]);
            assert_eq!(rows, [row("10", "a$$b;c"), row("11", "a$$b;c"), row("20", "last")], "{kind:?}");
        }
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => {
            assert!(rows.is_empty(), "{kind:?}: {rows:?}");
            return;
        }
    }

    // A CREATE goes to the server up to the `$$`, with what's after its `;`: all of it runs, up
    // to what fails, which is said.
    let made = db.q("made");
    let script = format!(
        "DELIMITER $$\nCREATE TABLE {made} (id INT PRIMARY KEY); INSERT INTO {made} VALUES (1), (2);$$\n\
         CREATE INDEX a ON {made} (id); INSERT INTO {made} VALUES (3); INSERT INTO {made} VALUES (1);$$"
    );
    let sent: Vec<&str> =
        ottosql::editor::sql::statements(&script, db.d()).into_iter().map(|r| &script[r]).collect();
    assert_eq!(sent.len(), 2, "{kind:?}: {sent:?}");
    db.exec(sent[0]).await;
    assert_eq!(db.count("made").await, 2, "{kind:?}");
    let failed = db.try_exec(sent[1]).await.unwrap_err();
    assert!(failed.failure.message.contains("Duplicate"), "{kind:?}: {failed:?}");
    assert_eq!(db.count("made").await, 3, "{kind:?}");
}

/// What's up to the `$$` is sent as it is, so it may hold more than its first word says.
async fn prod_asks_before_a_write_after_a_delimiter_line(db: &Db) {
    use egui_kittest::kittest::Queryable;
    let kind = db.kind;
    db.people(3).await;
    let people = db.q("people");
    let delete = |id: u32| format!("DELETE FROM {people} WHERE id = {id}");
    let changed = db.changed(1);
    let one = (format!("DELIMITER $$\n{}$$", delete(1)), changed.clone());
    let second =
        (format!("DELIMITER $$\nSELECT 1; {}$$\nDELIMITER ;", delete(2)), "2 statements · ".to_owned());
    // Its server counts the rows of a block's last statement only.
    let block = (format!("DELIMITER //\nBEGIN NOT ATOMIC SET @a = 1; {}; END//", delete(3)), changed.clone());
    let writes = match kind {
        Kind::Mariadb => vec![one, second, block],
        Kind::Mysql => vec![one, second],
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => vec![(delete(1), changed)],
    };
    let gone = writes.len() as u64;
    in_a_window_on(db, Environment::Prod, move |app| {
        for (sql, said) in writes {
            paste_and_run_all(app, &sql);
            assert!(app.query_by_label_contains("Don't ask again").is_some(), "{kind:?}: {sql} ran unasked");
            app.get_by_label("Run").click();
            common::wait_for(app, &said);
        }
    })
    .await;
    assert_eq!(db.count("people").await, 3 - gone, "{kind:?}");
}

/// What EXECUTE runs isn't in it, and MySQL's LOAD DATA fills a table from a file: until 27 Dec
/// 2026 neither was asked about on Staging and Prod.
async fn prod_asks_before_what_was_prepared_or_loads_a_file(db: &Db) {
    use egui_kittest::kittest::Queryable;
    let kind = db.kind;
    db.people(3).await;
    let people = db.q("people");
    let delete = format!("DELETE FROM {people} WHERE id = 1");
    let prepared = match kind {
        Kind::Postgres | Kind::Duckdb => format!("PREPARE gone AS {delete};\nEXECUTE gone;"),
        Kind::Mysql | Kind::Mariadb => format!("PREPARE gone FROM '{delete}';\nEXECUTE gone;"),
        // They have none: the statement itself.
        Kind::Sqlite | Kind::Clickhouse => format!("SELECT 1;\n{delete};"),
    };
    // Where LOAD loads an extension, it's not asked about: the server says it has none of the
    // name. SQLite and ClickHouse have no LOAD, and what isn't known is asked about.
    let load = match kind {
        Kind::Mysql | Kind::Mariadb => format!("LOAD DATA INFILE '/no-such.csv' INTO TABLE {people}"),
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => {
            "LOAD 'ottosql_no_such'".to_owned()
        }
    };
    let asks = match kind {
        Kind::Mysql | Kind::Mariadb | Kind::Sqlite | Kind::Clickhouse => true,
        Kind::Postgres | Kind::Duckdb => false,
    };
    in_a_window_on(db, Environment::Prod, move |app| {
        paste_and_run_all(app, &prepared);
        assert!(app.query_by_label_contains("1 of them changes data").is_some(), "{kind:?}: ran unasked");
        app.get_by_label("Run").click();
        common::wait_for(app, "2 statements · ");

        paste_and_run_all(app, &load);
        assert_eq!(app.query_by_label_contains("Run this on").is_some(), asks, "{kind:?}: {load}");
        if asks {
            app.get_by_label("Cancel").click();
            app.run_ok();
        } else {
            common::wait_for(app, "Failed at line 1");
        }
    })
    .await;
    assert_eq!(db.count("people").await, 2, "{kind:?}");
}

/// EXPLAIN ANALYZE, and MariaDB's ANALYZE, run what they explain: until 27 Dec 2026 a DELETE in one
/// deleted its rows on Staging and Prod unasked.
async fn prod_asks_before_a_write_is_explained_by_running_it(db: &Db) {
    use egui_kittest::kittest::Queryable;
    let kind = db.kind;
    db.people(4).await;
    let people = db.q("people");
    let delete = |id: u32| format!("DELETE FROM {people} WHERE id = {id}");
    let (ways, plain): (&[&str], &[&str]) = match kind {
        Kind::Postgres => (
            &["EXPLAIN ANALYZE", "EXPLAIN (VERBOSE, ANALYZE)", "EXPLAIN (ANALYZE, FORMAT JSON)"],
            &["EXPLAIN", "EXPLAIN (VERBOSE)"],
        ),
        Kind::Duckdb => (&["EXPLAIN ANALYZE", "EXPLAIN (ANALYZE)"], &["EXPLAIN"]),
        Kind::Mariadb => (&["ANALYZE", "ANALYZE FORMAT=JSON", "/*M!100100 ANALYZE */"], &["EXPLAIN"]),
        Kind::Mysql => (&["EXPLAIN ANALYZE", "EXPLAIN ANALYZE FORMAT=TREE"], &["EXPLAIN"]),
        // It only plans.
        Kind::Sqlite => (&[], &["EXPLAIN", "EXPLAIN QUERY PLAN"]),
        // It runs only what reads, and shows a change just as it has understood it.
        Kind::Clickhouse => (&[], &["EXPLAIN AST"]),
    };
    let writes: Vec<String> = ways.iter().zip(1..).map(|(way, id)| format!("{way} {}", delete(id))).collect();
    let mut reads: Vec<String> = plain.iter().map(|way| format!("{way} {}", delete(4))).collect();
    reads.extend(ways.iter().map(|way| format!("{way} SELECT * FROM {people}")));
    let gone = match kind {
        // MySQL only makes as if, and is asked about all the same.
        Kind::Mysql => 0,
        Kind::Sqlite | Kind::Postgres | Kind::Mariadb | Kind::Duckdb | Kind::Clickhouse => {
            writes.len() as u64
        }
    };
    in_a_window_on(db, Environment::Prod, move |app| {
        let ran = |app: &mut common::WorkspaceApp, sql: &str| {
            common::wait_until(app, &format!("{sql} to have run"), |a| {
                assert!(a.query_by_label_contains("Failed at line").is_none(), "{kind:?}: {sql}");
                a.query_by_role_and_label(egui::Role::Grid, "Query results").is_some()
            });
        };
        for sql in reads {
            paste_and_run_all(app, &sql);
            assert!(app.query_by_label_contains("Run this on").is_none(), "{kind:?}: {sql} was asked about");
            ran(app, &sql);
        }
        for sql in writes {
            paste_and_run_all(app, &sql);
            assert!(app.query_by_label_contains("Run this on").is_some(), "{kind:?}: {sql} ran unasked");
            app.get_by_label("Run").click();
            ran(app, &sql);
        }
    })
    .await;
    assert_eq!(db.count("people").await, 4 - gone, "{kind:?}: each deletes a row");

    if kind == Kind::Clickhouse {
        return;
    }
    // In a transaction that's lost, it's one of the changes that are.
    let mut console = db.session.console().await.unwrap();
    let explained = ways.last().map(|way| format!("{way} {}", delete(4)));
    let asked = explained.unwrap_or_else(|| delete(4));
    for (sql, line) in [("BEGIN", 1), (&asked, 2), (&format!("{} SELECT 1", plain[0]), 3)] {
        query::run(&mut console, sql, None).await.unwrap_or_else(|e| panic!("{kind:?}: {sql}: {e:?}"));
        console.ran(sql, line);
    }
    let open = console.held().transaction.as_ref().unwrap_or_else(|| panic!("{kind:?}: none open"));
    assert_eq!(open.changes, [("DELETE".to_owned(), 2)], "{kind:?}: {asked}");
    query::run(&mut console, "ROLLBACK", None).await.unwrap();
    console.discard();
}

/// Until 27 Dec 2026 Staging and Prod asked about the writes on a list, and what wasn't on it ran:
/// PostgreSQL's SELECT … INTO, MySQL's SET GLOBAL. Now they ask about all but what's on one.
async fn prod_asks_about_all_but_what_is_known_to_change_nothing(db: &Db) {
    use egui_kittest::kittest::Queryable;
    let kind = db.kind;
    db.people(3).await;
    let (people, made) = (db.q("people"), db.q("made"));
    // What runs all day, each on its own server, unasked.
    let mut everyday = vec![format!("SELECT count(*) FROM {people}")];
    if kind != Kind::Clickhouse {
        everyday.insert(0, "BEGIN".to_owned());
        everyday.push("ROLLBACK".to_owned());
    }
    everyday.extend(
        match kind {
            Kind::Postgres => {
                &["SHOW work_mem", "SET work_mem = '8MB'", "RESET work_mem", "ANALYZE pg_class"][..]
            }
            Kind::Mysql | Kind::Mariadb => &[
                "SHOW TABLES",
                "SET NAMES utf8mb4",
                "SET @password = 1",
                "SELECT 1 INTO @n",
                "UNLOCK TABLES",
            ],
            Kind::Sqlite => &["PRAGMA user_version", "PRAGMA table_info(people)", "ANALYZE"],
            Kind::Duckdb => {
                &["SHOW TABLES", "SET TimeZone = 'UTC'", "PRAGMA database_size", "SUMMARIZE SELECT 1"]
            }
            Kind::Clickhouse => &[
                "SHOW TABLES",
                "SHOW PROCESSLIST",
                "SET max_threads = 2",
                "DESCRIBE TABLE system.one",
                "EXISTS TABLE system.one",
                "EXPLAIN SELECT 1",
            ],
        }
        .iter()
        .map(|sql| (*sql).to_owned()),
    );
    let (writes, may) = ("The statement changes data or schema", "The statement may change the database");
    // Each asked about, and not run.
    let asked = match kind {
        Kind::Postgres => vec![
            (format!("SELECT * INTO {made} FROM {people}"), writes),
            (format!("WITH x AS (SELECT * FROM {people}) SELECT * INTO {made} FROM x"), writes),
        ],
        Kind::Mysql | Kind::Mariadb => vec![
            (format!("SET STATEMENT max_statement_time=5 FOR DELETE FROM {people}"), writes),
            ("SET GLOBAL ottosql_no_such = 1".to_owned(), may),
            (format!("OPTIMIZE TABLE {people}"), may),
        ],
        Kind::Sqlite => vec![("PRAGMA user_version = 7".to_owned(), may)],
        Kind::Duckdb => vec![("EXPORT DATABASE 'ottosql_no_such'".to_owned(), may)],
        Kind::Clickhouse => vec![
            (format!("SET max_threads = 2 PARALLEL WITH DROP TABLE {people}"), writes),
            (format!("OPTIMIZE TABLE {people}"), writes),
            ("SYSTEM FLUSH LOGS".to_owned(), writes),
            ("KILL QUERY WHERE query_id = 'ottosql_no_such'".to_owned(), writes),
            ("SET DEFAULT ROLE NONE TO root".to_owned(), may),
        ],
    };
    let several = format!("{};\nFROBNICATE;\nDELETE FROM {people};\nSELECT 1", asked[0].0);
    let total = everyday.len();
    let script = everyday.join(";\n");
    in_a_window_on(db, Environment::Prod, move |app| {
        paste_and_run_all(app, &script);
        assert!(app.query_by_label_contains("Don't ask again").is_none(), "{kind:?}: asked about {script}");
        common::wait_for(app, &format!("{total} statements · "));
        for (sql, why) in asked {
            paste_and_run_all(app, &sql);
            assert!(app.query_by_label_contains(why).is_some(), "{kind:?}: {sql}");
            app.get_by_label("Cancel").click();
            app.run_ok();
        }
        // Of several, each that's asked about is named, and the last isn't.
        paste_and_run_all(app, &several);
        let said = common::painted(app).into_iter().map(|t| t.0).find(|t| t.contains("3 of them")).unwrap();
        assert!(said.starts_with("3 of them change, or may change, the database or its settings:\nline 1: "));
        assert!(said.contains("line 2: FROBNICATE\nline 3: DELETE") && !said.contains("line 4"), "{said}");
        app.get_by_label("Cancel").click();
        app.run_ok();
    })
    .await;
    only_people_as_made(db).await;
    assert_eq!(db.count("people").await, 3, "{kind:?}");
}

/// What a query tab makes, renames and drops is so in the list beside it, with nothing pressed,
/// once anyone else could see it too (until 27 Dec 2026 it took ⌘R on a table's tab;
/// ISSUES-OTHERS.md, 11).
async fn the_lists_follow_what_a_query_tab_runs(db: &Db) {
    use egui::{Event, Role};
    use egui_kittest::kittest::Queryable;
    let (first, renamed, view) = (db.t("first"), db.t("renamed"), db.t("seen"));
    let (q_first, q_renamed, q_view) = (db.q("first"), db.q("renamed"), db.q("seen"));
    // One more thing the list has, where there is one.
    let (object, make_object, drop_object) = match db.kind {
        Kind::Sqlite => (None, String::new(), String::new()),
        Kind::Postgres | Kind::Mariadb | Kind::Duckdb => (
            Some(db.t("counted")),
            format!("CREATE SEQUENCE {};", db.q("counted")),
            format!("DROP SEQUENCE {};", db.q("counted")),
        ),
        Kind::Mysql => (
            Some(db.t("counted")),
            format!("CREATE FUNCTION {}() RETURNS INT DETERMINISTIC RETURN 1;", db.q("counted")),
            format!("DROP FUNCTION {};", db.q("counted")),
        ),
        Kind::Clickhouse => (
            Some(db.t("counted")),
            format!("CREATE FUNCTION {} AS () -> 1;", db.q("counted")),
            format!("DROP FUNCTION {};", db.q("counted")),
        ),
    };
    // MySQL and MariaDB commit what's open before a CREATE, so it's there at once.
    let (begin, at_once) = match db.kind {
        Kind::Mysql | Kind::Mariadb => (Some("START TRANSACTION"), true),
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb => (Some("BEGIN"), false),
        Kind::Clickhouse => (None, true),
    };
    let rename = match db.kind {
        Kind::Clickhouse => format!("RENAME TABLE {q_first} TO {q_renamed}"),
        Kind::Sqlite | Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Duckdb => {
            format!("ALTER TABLE {q_first} RENAME TO {q_renamed}")
        }
    };
    let prefix = db.prefix.clone();
    in_a_window(db, move |app| {
        // The others' tables are in the list too.
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(prefix));
        app.run_ok();
        let listed = |a: &common::WorkspaceApp, name: &str| {
            a.query_by_role_and_label(Role::ListBoxOption, name).is_some()
        };

        paste_and_run_all(app, &format!("CREATE TABLE {q_first} (id INTEGER PRIMARY KEY)"));
        common::wait_until(app, "the table made", |a| listed(a, &first));

        paste_and_run_all(app, &rename);
        common::wait_until(app, "its new name", |a| listed(a, &renamed) && !listed(a, &first));

        // Several at once, one of which can't be: what was made before it is there.
        let sql = format!("CREATE VIEW {q_view} AS SELECT id FROM {q_renamed}; {make_object} SELECT nope");
        paste_and_run_all(app, &sql);
        common::wait_until(app, "the view", |a| listed(a, &view));
        if let Some(object) = &object {
            common::wait_until(app, "the sequence or function", |a| listed(a, object));
        }

        paste_and_run_all(app, &format!("DROP VIEW {q_view}; DROP TABLE {q_renamed}; {drop_object}"));
        common::wait_until(app, "nothing left", |a| {
            !listed(a, &view) && !listed(a, &renamed) && object.as_ref().is_none_or(|o| !listed(a, o))
        });

        let Some(begin) = begin else { return };
        // In a transaction, it's there for others once that's committed, in a later run too.
        paste_and_run_all(app, &format!("{begin}; CREATE TABLE {q_first} (id INTEGER PRIMARY KEY);"));
        if at_once {
            common::wait_until(app, "the table made", |a| listed(a, &first));
        } else {
            common::wait_until(app, "the run", |a| {
                a.query_by_label_contains("2 statements · 0 results").is_some()
            });
            assert!(!listed(app, &first));
        }
        paste_and_run_all(app, "COMMIT");
        common::wait_until(app, "the table committed", |a| listed(a, &first));
        paste_and_run_all(app, &format!("DROP TABLE {q_first}"));
        common::wait_until(app, "it's gone", |a| !listed(a, &first));
    })
    .await;
}

async fn a_query_tab_keeps_its_transaction(db: &Db) {
    let info = db.people(3).await;
    let shape = db.shape(&info).await;
    let name_now = || async {
        let rows = browse::page(&db.session, &info.table, &shape, 0, 1, None).await.unwrap();
        texts(&rows)[0][col(&shape, "name")].clone()
    };
    let mut console = db.session.console().await.unwrap();
    let rename = format!("UPDATE {} SET name = 'changed' WHERE id = 1", db.q("people"));
    for sql in ["BEGIN", rename.as_str()] {
        query::run(&mut console, sql, None).await.unwrap_or_else(|e| panic!("{:?}: {e:?}", db.kind));
    }
    assert_eq!(name_now().await.as_deref(), Some("p01"), "{:?}: not yet seen elsewhere", db.kind);
    let own = format!("SELECT name FROM {} WHERE id = 1", db.q("people"));
    let seen = query::run(&mut console, &own, None).await.unwrap();
    assert_eq!(texts(&seen.rows)[0][0].as_deref(), Some("changed"), "{:?}: seen in the tab", db.kind);
    query::run(&mut console, "ROLLBACK", None).await.unwrap();
    assert_eq!(name_now().await.as_deref(), Some("p01"), "{:?}: rolled back", db.kind);

    for sql in ["BEGIN", rename.as_str(), "COMMIT"] {
        query::run(&mut console, sql, None).await.unwrap_or_else(|e| panic!("{:?}: {e:?}", db.kind));
    }
    assert_eq!(name_now().await.as_deref(), Some("changed"), "{:?}: committed", db.kind);
    console.discard();
}

/// Another schema picked while a transaction is open is the one names are looked for in
/// once it's rolled back, which a server may have undone the switch with; and one that has
/// failed takes the ROLLBACK, which the switch isn't tried before.
async fn a_query_tab_keeps_to_its_schema_through_a_rollback(db: &Db) {
    // Only these look for a name in one schema and then another.
    let Some(home) = db.d().home_schema() else { return };
    let (one, two) = (db.t("one"), db.t("two"));
    let table = db.q("here");
    let drop = |schema: &str| format!("DROP SCHEMA IF EXISTS {} CASCADE", db.d().quote(schema));
    for schema in [&one, &two] {
        db.exec(&drop(schema)).await;
        db.exec(&format!("CREATE SCHEMA {}", db.d().quote(schema))).await;
    }
    for schema in [home, &one, &two] {
        let made = db.d().in_schema(Some(schema), &db.t("here"));
        db.exec(&format!("CREATE TABLE {made} AS SELECT {} AS here", db.text(schema))).await;
    }
    let mut console = db.session.console().await.unwrap();
    // As the window runs each statement of a query tab.
    async fn run(
        console: &mut query::Console,
        sql: &str,
        schema: Option<&str>,
    ) -> Result<Option<String>, String> {
        console.before(sql, schema).await.map_err(|f| f.message)?;
        let out = query::run(console, sql, None).await.map_err(|e| e.failure.message)?;
        console.ran(sql, 1);
        Ok(texts(&out.rows).into_iter().next().and_then(|row| row.into_iter().next()).flatten())
    }
    let ask = format!("SELECT here FROM {table}");
    let of = |schema: &str| Ok(Some(schema.to_owned()));
    let (first, second) = (Some(one.as_str()), Some(two.as_str()));
    for ends in ["ROLLBACK", "COMMIT"] {
        // Picked in the transaction, from each to another, and back to the usual.
        for (before, after) in [(None, first), (first, second), (second, None)] {
            assert_eq!(run(&mut console, &ask, before).await, of(before.unwrap_or(home)), "{:?}", db.kind);
            run(&mut console, "BEGIN", before).await.unwrap();
            assert_eq!(run(&mut console, &ask, after).await, of(after.unwrap_or(home)), "{:?}", db.kind);
            run(&mut console, ends, after).await.unwrap();
            assert_eq!(
                run(&mut console, &ask, after).await,
                of(after.unwrap_or(home)),
                "{:?}: {before:?} to {after:?}, {ends}",
                db.kind
            );
            // The same in one that has failed, picked before and after it did.
            run(&mut console, "BEGIN", before).await.unwrap();
            run(&mut console, &ask, before).await.unwrap();
            run(&mut console, "SELECT nope", before).await.unwrap_err();
            run(&mut console, &ask, after).await.expect_err("it has failed");
            let ended = run(&mut console, ends, after).await;
            // PostgreSQL gives a COMMIT then for a ROLLBACK. DuckDB says it's done, having kept
            // nothing, which the app doesn't.
            if db.kind == Kind::Duckdb && ends == "COMMIT" {
                let refused = ended.expect_err("nothing was committed");
                assert!(refused.starts_with("Not committed: something before it"), "{refused}");
            } else {
                ended.unwrap_or_else(|e| panic!("{:?}: {ends}: {e}", db.kind));
            }
            assert!(console.held().transaction.is_none(), "{:?}: {ends}", db.kind);
            assert_eq!(run(&mut console, &ask, after).await, of(after.unwrap_or(home)), "{:?}", db.kind);
        }
    }
    console.discard();
    for schema in [&one, &two] {
        db.exec(&drop(schema)).await;
    }
}

/// Whether a grid shows a cell of just this.
fn drew(app: &common::WorkspaceApp, text: &str) -> bool {
    common::painted(app).iter().any(|(t, ..)| t == text)
}

/// The schema the toolbar names is where names are looked for, whoever chose it: the toolbar
/// moves when a query tab's own SQL does it, back when a transaction that did is undone, and
/// takes the queries with it when it's picked there again (until 27 Dec 2026 it went on naming
/// the one before; ISSUES-OTHERS.md, 12).
async fn the_toolbar_follows_the_search_path_a_query_tab_sets(db: &Db) {
    use egui::Role;
    use egui_kittest::kittest::Queryable;
    let home = match db.kind {
        // Each shows one schema or none, and has no path to set.
        Kind::Sqlite | Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => return,
        Kind::Postgres => "public",
        Kind::Duckdb => "main",
    };
    let (one, empty) = (db.t("one"), db.t("empty"));
    let (q_one, q_empty) = (db.d().quote(&one), db.d().quote(&empty));
    let (table, alone, q_alone) = (db.q("here"), db.t("alone"), db.q("alone"));
    for schema in [&q_one, &q_empty] {
        db.exec(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
        db.exec(&format!("CREATE SCHEMA {schema}")).await;
    }
    for (schema, row) in [(home, "from-the-home-one"), (&one, "from-the-other")] {
        let made = db.d().in_schema(Some(schema), &db.t("here"));
        db.exec(&format!("CREATE TABLE {made} AS SELECT {} AS here", db.text(row))).await;
    }
    db.exec(&format!("CREATE TABLE {} AS SELECT 1 AS id", db.d().in_schema(Some(&one), &alone))).await;
    // Each database's ways to say it.
    let ways: Vec<String> = match db.kind {
        Kind::Sqlite | Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => unreachable!(),
        Kind::Postgres => vec![
            format!("SET search_path TO {q_one}, public"),
            format!("set schema {}", db.text(&one)),
            format!("SELECT set_config('search_path', {}, false)", db.text(&q_one)),
            format!("DO $$ BEGIN SET search_path = {q_one}; END $$"),
        ],
        Kind::Duckdb => {
            vec![
                format!("SET search_path = {}", db.text(&q_one)),
                format!("USE {q_one}"),
                format!("SET schema = {}", db.text(&q_one)),
            ]
        }
    };
    let kind = db.kind;
    let made = [q_one.clone(), q_empty.clone()];
    let undoes_set = undoes_set(kind);
    in_a_window(db, move |app| {
        let on = |app: &mut common::WorkspaceApp, schema: &str, after: &str| {
            common::wait_until(app, &format!("{kind:?}: the toolbar on {schema} after {after}"), |a| {
                a.query_by_role_and_label(Role::ComboBox, schema).is_some()
            });
        };
        let finds = |app: &mut common::WorkspaceApp, row: &str, after: &str| {
            paste_and_run_all(app, &format!("SELECT here FROM {table}"));
            common::wait_until(app, &format!("{kind:?}: {row} after {after}"), |a| drew(a, row));
        };
        let pick = |app: &mut common::WorkspaceApp, from: &str, to: &str| {
            app.get_by_role_and_label(Role::ComboBox, from).click();
            app.run_ok();
            app.get_by_role_and_label(Role::MenuItemRadio, to).click();
            app.run_ok();
        };
        let listed =
            |a: &common::WorkspaceApp| a.query_by_role_and_label(Role::ListBoxOption, &alone).is_some();
        on(app, home, "opening");
        finds(app, "from-the-home-one", "opening");
        for way in &ways {
            paste_and_run_all(app, way);
            on(app, &one, way);
            assert!(listed(app), "{kind:?}: its tables are listed after {way}");
            finds(app, "from-the-other", way);
            // Picked there, it's the toolbar's again, though that's where it was before.
            pick(app, &one, home);
            finds(app, "from-the-home-one", "picking it again");
            assert!(!listed(app));
        }
        paste_and_run_all(app, &ways[0]);
        on(app, &one, &ways[0]);
        paste_and_run_all(app, "RESET search_path");
        on(app, home, "RESET");
        finds(app, "from-the-home-one", "RESET");

        // Set in a transaction, it's undone with it, but on DuckDB, whose settings aren't part
        // of one. The rest of a run is where it was set to.
        paste_and_run_all(app, &format!("BEGIN; {}; SELECT * FROM {q_alone}", ways[0]));
        common::wait_until(app, "the rest of the run", |a| {
            a.query_by_label_contains("3 statements · 1 result").is_some()
        });
        on(app, &one, "BEGIN and SET");
        paste_and_run_all(app, "ROLLBACK");
        if undoes_set {
            on(app, home, "ROLLBACK");
            finds(app, "from-the-home-one", "ROLLBACK");
        } else {
            finds(app, "from-the-other", "ROLLBACK");
            pick(app, &one, home);
        }

        // One with nothing in it is named too, as what's made next goes there.
        let to_empty = ways[0].replace(&q_one, &q_empty);
        paste_and_run_all(app, &to_empty);
        on(app, &empty, &to_empty);
        assert!(!listed(app) && app.query_by_label("No tables yet").is_some());
        // Gone, it's the usual one again.
        paste_and_run_all(app, &format!("DROP SCHEMA {q_empty}"));
        on(app, home, "dropping it");
        finds(app, "from-the-home-one", "dropping it");

        // Other settings leave it alone.
        pick(app, home, &one);
        paste_and_run_all(app, "SET TimeZone = 'UTC'");
        finds(app, "from-the-other", "another setting");
        assert!(app.query_by_role_and_label(Role::ComboBox, &one).is_some());
    })
    .await;
    for schema in &made {
        db.exec(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE")).await;
    }
}

/// Whether a setting made in a transaction goes with it when it's rolled back.
fn undoes_set(kind: Kind) -> bool {
    match kind {
        Kind::Postgres => true,
        Kind::Sqlite | Kind::Mysql | Kind::Mariadb | Kind::Duckdb | Kind::Clickhouse => false,
    }
}

/// What the window's told after each run: where the path leads once SQL moved it, and nothing
/// when it didn't. What the SQL set stays as it was written until another schema is picked.
async fn a_query_tab_s_path_is_told_only_when_it_moves(db: &Db) {
    let one = db.t("one");
    let q_one = db.d().quote(&one);
    let mut console = db.session.console().await.unwrap();
    /// A run of one statement, as the window makes it on `picked`: what it's told.
    async fn run(console: &mut query::Console, sql: &str, picked: Option<&str>) -> Option<Option<String>> {
        console.before(sql, picked).await.unwrap_or_else(|f| panic!("{sql}: {f:?}"));
        if query::run(console, sql, None).await.is_ok() {
            console.ran(sql, 1);
        }
        console.moved_to().await
    }
    let home = match db.kind {
        // Told nothing, whatever's set.
        Kind::Sqlite => {
            assert_eq!(run(&mut console, "PRAGMA cache_size = 2000", None).await, None);
            return console.discard();
        }
        Kind::Mysql | Kind::Mariadb => {
            assert_eq!(run(&mut console, "SET @a = 1", None).await, None);
            return console.discard();
        }
        Kind::Clickhouse => {
            assert_eq!(run(&mut console, "SET max_threads = 2", None).await, None);
            return console.discard();
        }
        Kind::Postgres => "public",
        Kind::Duckdb => "main",
    };
    db.exec(&format!("DROP SCHEMA IF EXISTS {q_one} CASCADE")).await;
    db.exec(&format!("CREATE SCHEMA {q_one}")).await;
    let to = |schema: &str| Some(Some(schema.to_owned()));
    let set = match db.kind {
        Kind::Sqlite | Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => unreachable!(),
        Kind::Postgres => format!("SET search_path TO {q_one}"),
        Kind::Duckdb => format!("SET search_path = {}", db.text(&q_one)),
    };
    for picked in [None, Some(home)] {
        for sql in ["SELECT 1", "SET TimeZone = 'UTC'", "RESET search_path"] {
            assert_eq!(run(&mut console, sql, picked).await, None, "{:?} {picked:?}: {sql}", db.kind);
        }
        assert_eq!(run(&mut console, &set, picked).await, to(&one), "{:?} {picked:?}", db.kind);
        // The same again is no news, and the window has it as its own now.
        assert_eq!(run(&mut console, &set, Some(&one)).await, None, "{:?}", db.kind);
        assert_eq!(run(&mut console, "RESET search_path", Some(&one)).await, to(home), "{:?}", db.kind);
    }

    // One that has failed can't say where it is, and says once it's over. DuckDB keeps what's
    // set in a transaction that's undone.
    run(&mut console, "BEGIN", Some(home)).await;
    assert_eq!(run(&mut console, &set, Some(home)).await, to(&one));
    assert_eq!(run(&mut console, "SELECT nope", Some(&one)).await, None);
    let undone = if undoes_set(db.kind) { to(home) } else { None };
    assert_eq!(run(&mut console, "ROLLBACK", Some(&one)).await, undone, "{:?}", db.kind);

    // Picked in the toolbar during one, it's the person's word and outlives it, whatever else
    // is set there, and where the SQL had gone before.
    for before_it in ["SELECT 1", set.as_str()] {
        run(&mut console, "RESET search_path", Some(home)).await;
        run(&mut console, "BEGIN", Some(home)).await;
        run(&mut console, before_it, Some(home)).await;
        let other = if before_it == "SELECT 1" { one.as_str() } else { home };
        for sql in ["SELECT 1", "SET TimeZone = 'UTC'", "ROLLBACK", "SELECT 1"] {
            assert_eq!(run(&mut console, sql, Some(other)).await, None, "{:?} {before_it}: {sql}", db.kind);
        }
        let shown = query::run(&mut console, "SELECT current_schema()", None).await.unwrap();
        assert_eq!(shown.rows[0][0].as_deref(), Some(other), "{:?} after {before_it}", db.kind);
    }
    run(&mut console, "SELECT 1", Some(home)).await;

    if db.kind == Kind::Postgres {
        async fn path(console: &mut query::Console) -> Option<String> {
            let shown = query::run(console, "SHOW search_path", None).await.unwrap();
            shown.rows[0][0].as_deref().map(str::to_owned)
        }
        // SET LOCAL lasts as long as its transaction, however that ends.
        run(&mut console, "BEGIN", Some(home)).await;
        let local = set.replace("SET", "SET LOCAL");
        assert_eq!(run(&mut console, &local, Some(home)).await, to(&one));
        assert_eq!(run(&mut console, "COMMIT", Some(&one)).await, to(home));

        // Its own catalog, looked in whatever the path says, isn't a schema to be in.
        assert_eq!(run(&mut console, "SET search_path = pg_catalog, public", Some(home)).await, None);
        assert_eq!(path(&mut console).await.as_deref(), Some("pg_catalog, public"));
        run(&mut console, "SELECT 1", Some(home)).await;
        assert_eq!(path(&mut console).await.as_deref(), Some("pg_catalog, public"), "kept as written");

        // To none that's there, as pg_dump's scripts do: the next run is on the window's again.
        let nowhere = "SELECT pg_catalog.set_config('search_path', '', false)";
        assert_eq!(run(&mut console, nowhere, Some(home)).await, Some(None));
        run(&mut console, "SELECT 1", Some(home)).await;
        assert!(path(&mut console).await.unwrap().contains("public"));
        // With no schema to pick, too.
        assert_eq!(run(&mut console, nowhere, None).await, Some(None));
        run(&mut console, "SELECT 1", None).await;
        assert!(path(&mut console).await.unwrap().contains("public"));

        // A setting before a transaction's first query is still taken after it's begun.
        run(&mut console, "BEGIN", Some(home)).await;
        run(&mut console, "SET TRANSACTION READ ONLY", Some(home)).await;
        console.before("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE", Some(home)).await.unwrap();
        query::run(&mut console, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE", None).await.unwrap();
        run(&mut console, "ROLLBACK", Some(home)).await;
    }
    console.discard();
    db.exec(&format!("DROP SCHEMA IF EXISTS {q_one} CASCADE")).await;
}

/// A table named with the schema it's in anyway, `public.users`, has its columns and its keys
/// offered as `users` does (until 27 Dec 2026 it had none; ISSUES-OTHERS.md, 14).
async fn autocomplete_knows_a_table_named_with_its_schema(db: &Db) {
    use egui::Event;
    use egui::accesskit::Role;
    use egui_kittest::kittest::Queryable;
    // Where a name without a schema is found.
    let schema = match db.kind {
        Kind::Postgres => "public".to_owned(),
        Kind::Duckdb | Kind::Sqlite => "main".to_owned(),
        Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => db.config.server.database.clone(),
    };
    let (parent, child) = (db.t("parent"), db.t("child"));
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, nickname VARCHAR(20))", db.q("parent"))).await;
    db.exec(&format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, parent_id INTEGER, FOREIGN KEY (parent_id) REFERENCES {} (id))",
        db.q("child"),
        db.q("parent")
    ))
    .await;
    let (kind, prefix) = (db.kind, db.prefix.clone());
    in_a_window(db, move |app| {
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(prefix));
        common::wait_until(app, "the tables", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &child).is_some()
        });
        let mut offers = |sql: String, wanted: &str| offers(app, kind, &sql, wanted);
        offers(format!("select * from {schema}.{parent} p where p."), "nickname");
        offers(format!("select * from {schema}.{parent} where {parent}."), "nickname");
        offers(format!("select * from {schema}.{parent} where nick"), "nickname");
        offers(format!("insert into {schema}.{parent} (id, "), "nickname");
        offers(format!("update {schema}.{parent} set nick"), "nickname");
        // It keeps no foreign keys to join by.
        if kind != Kind::Clickhouse {
            offers(format!("select * from {schema}.{child} c join "), &format!("{parent} "));
        }
        offers(format!("select * from {schema}."), &parent);
    })
    .await;
}

/// What autocomplete's list has, top first.
fn offered(app: &common::WorkspaceApp) -> Vec<String> {
    use egui::accesskit::Role;
    use egui_kittest::kittest::{NodeT, Queryable};
    app.query_all_by_role(Role::ListBoxOption).filter_map(|o| o.accesskit_node().label()).collect()
}

/// Types `sql` in a query tab of its own and waits for autocomplete to offer what begins with
/// `wanted` at its end.
fn offers(app: &mut common::WorkspaceApp, kind: Kind, sql: &str, wanted: &str) {
    use egui::{Event, Key, Modifiers};
    use egui_kittest::kittest::Queryable;
    app.key_press_modifiers(Modifiers::COMMAND, Key::T);
    app.run_ok();
    app.get_by_label("SQL editor").focus();
    app.run_ok();
    app.event(Event::Text(sql.to_owned()));
    app.run_ok();
    app.key_press_modifiers(Modifiers::CTRL, Key::Space);
    app.run_ok();
    common::wait_until(app, &format!("{kind:?}: {wanted} at the end of {sql}"), |a| {
        offered(a).iter().any(|label| label.starts_with(wanted))
    });
}

/// A name used in a query and in one inside it is each one's own table (until 27 Dec 2026 the
/// outer one got the inner table's columns; ISSUES-OTHERS.md, 20).
async fn autocomplete_gives_a_name_its_own_query_s_table(db: &Db) {
    use egui::Event;
    use egui::accesskit::Role;
    use egui_kittest::kittest::Queryable;
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, outer_note INTEGER)", db.q("out"))).await;
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, inner_note INTEGER)", db.q("in"))).await;
    let (kind, prefix, listed) = (db.kind, db.prefix.clone(), db.t("in"));
    let (out, inner) = (db.q("out"), db.q("in"));
    // Both are its to use, so the database agrees that they're two.
    let whole = format!(
        "SELECT x.outer_note FROM {out} x WHERE x.id IN (SELECT x.inner_note FROM {inner} x) AND x.outer_note > 1"
    );
    db.exec(&whole).await;
    in_a_window(db, move |app| {
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(prefix));
        common::wait_until(app, "the tables", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &listed).is_some()
        });
        let subquery = format!("select * from {out} x where x.id in (select x.inner_note from {inner} x");
        offers(app, kind, &format!("{subquery} where x."), "inner_note");
        assert!(!offered(app).contains(&"outer_note".to_owned()), "{kind:?}: {:?}", offered(app));
        offers(app, kind, &format!("{subquery}) and x."), "outer_note");
        assert!(!offered(app).contains(&"inner_note".to_owned()), "{kind:?}: {:?}", offered(app));
        offers(
            app,
            kind,
            &format!("select (select max(y.id) from {inner} y where y.id = x.id), oute"),
            "outer",
        );
        offers(app, kind, &format!("{subquery}) and oute"), "outer_note");
    })
    .await;
}

/// `excluded.` in an upsert has the columns of the table inserted into, and on MySQL the name the
/// row's given (until 27 Dec 2026, nothing; ISSUES-OTHERS.md, 21).
async fn autocomplete_knows_the_row_an_upsert_was_to_insert(db: &Db) {
    use egui::Event;
    use egui::accesskit::Role;
    use egui_kittest::kittest::Queryable;
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, visits INTEGER)", db.q("seen"))).await;
    let insert = format!("INSERT INTO {} (id, visits) VALUES (1, 5)", db.q("seen"));
    // The SQL up to where the column's name goes, and what comes after it.
    let (upserts, after): (Vec<&str>, &str) = match db.kind {
        Kind::Postgres | Kind::Sqlite | Kind::Duckdb => {
            (vec!["ON CONFLICT (id) DO UPDATE SET visits = excluded."], "")
        }
        Kind::Mysql => (
            vec!["AS new ON DUPLICATE KEY UPDATE visits = new.", "ON DUPLICATE KEY UPDATE visits = 9, "],
            "visits = 5",
        ),
        // It has no name for the row, only for its values.
        Kind::Mariadb => (vec!["ON DUPLICATE KEY UPDATE visits = 9, "], "visits = 5"),
        Kind::Clickhouse => unreachable!(),
    };
    // Each is what the database takes.
    db.exec(&insert).await;
    for upsert in &upserts {
        let after = if upsert.ends_with('.') { "visits" } else { after };
        db.exec(&format!("{insert} {upsert}{after}")).await;
    }
    assert_eq!(db.one(&format!("SELECT visits FROM {}", db.q("seen"))).await.as_deref(), Some("5"));
    let (kind, prefix, listed) = (db.kind, db.prefix.clone(), db.t("seen"));
    let upserts: Vec<String> = upserts.into_iter().map(|u| format!("{insert} {u}")).collect();
    in_a_window(db, move |app| {
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(prefix));
        common::wait_until(app, "the table", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &listed).is_some()
        });
        for upsert in upserts {
            offers(app, kind, &upsert, "visits");
        }
    })
    .await;
}

/// A temporary table is no list's, so autocomplete knows it from the SQL that made it: what's in
/// the tab, and once that's run, from any tab of the window until it's dropped (until 27 Dec 2026
/// it never did; ISSUES-OTHERS.md, 22).
async fn autocomplete_knows_a_temporary_table_once_it_s_made(db: &Db) {
    use egui::accesskit::Role;
    use egui::{Event, Key, Modifiers};
    use egui_kittest::kittest::Queryable;
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, visits INTEGER)", db.q("kept"))).await;
    let (kind, prefix, listed) = (db.kind, db.prefix.clone(), db.t("kept"));
    let (kept, temp, written) = (db.q("kept"), db.q("recent"), db.t("recent"));
    in_a_window(db, move |app| {
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(prefix));
        common::wait_until(app, "the table", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &listed).is_some()
        });
        // Before it's run.
        let made = format!("CREATE TEMPORARY TABLE {temp} AS SELECT id, visits AS amount FROM {kept}");
        offers(app, kind, &format!("{made}; select * from {temp} r where r."), "amount");
        // Once it has, with its SQL gone; and it's there to be read by the tab that offers it.
        let ran = |app: &mut common::WorkspaceApp, sql: &str| {
            paste_and_run_all(app, sql);
            common::wait_until(app, &format!("{kind:?}: {sql}"), |a| {
                a.query_by_label_contains("2 statements · 1 result").is_some()
            });
        };
        ran(app, &format!("{made}; SELECT count(amount) AS n FROM {temp}"));
        offers(app, kind, &format!("select * from {temp} r where r."), "amount");
        let begun = format!("select * from {}", &written[..written.len() - 2]);
        offers(app, kind, &begun, &written);
        // And dropped, it's nobody's.
        ran(app, &format!("DROP TABLE {temp}; SELECT 1 AS n"));
        app.key_press_modifiers(Modifiers::COMMAND, Key::T);
        app.run_ok();
        app.get_by_label("SQL editor").focus();
        app.run_ok();
        app.event(Event::Text(begun));
        app.run_ok();
        app.key_press_modifiers(Modifiers::CTRL, Key::Space);
        app.run_ok();
        assert!(!offered(app).contains(&written), "{kind:?}: {:?}", offered(app));
    })
    .await;
}

/// Each type offered for a column, and for CAST, is one the database has (ISSUES-OTHERS.md, 23).
async fn the_types_autocomplete_offers_are_taken(db: &Db) {
    // What goes in the brackets of those that want something in them.
    let clickhouse = db.kind == Kind::Clickhouse;
    let whole = |name: &str| match name.strip_suffix("()") {
        None => name.to_owned(),
        Some("LowCardinality" | "Nullable" | "Array") => name.replace("()", "(String)"),
        Some("Map" | "Tuple" | "Variant") => name.replace("()", "(String, Int32)"),
        Some("Nested") => "Nested(a Int32)".to_owned(),
        Some("Enum8" | "Enum16") => name.replace("()", "('a' = 1)"),
        Some("AggregateFunction" | "SimpleAggregateFunction") => name.replace("()", "(sum, Int64)"),
        Some("Decimal") => "Decimal(12, 2)".to_owned(),
        Some("enum" | "set") => name.replace("()", "('a', 'b')"),
        Some("struct") => "struct(a integer)".to_owned(),
        Some("map") => "map(varchar, integer)".to_owned(),
        Some("decimal" | "numeric") => name.replace("()", "(12, 2)"),
        Some(_) => name.replace("()", "(8)"),
    };
    db.as_declared().await;
    let mut refused = Vec::new();
    for name in ottosql::editor::types(db.d()) {
        let made = db.try_exec(&format!("CREATE TABLE {} (a {})", db.q("typed"), whole(name))).await;
        match made {
            Ok(_) => db.exec(&format!("DROP TABLE {}", db.q("typed"))).await,
            Err(e) => refused.push(format!("{name}: {}", e.failure.message)),
        }
    }
    for name in ottosql::editor::cast_types(db.d()) {
        // MySQL's, and MariaDB has all but one of them.
        if db.kind == Kind::Mariadb && name == "json" {
            continue;
        }
        // ClickHouse's take NULL only when they're made to.
        let name = whole(name);
        let value =
            if clickhouse { format!("defaultValueOfTypeName({})", db.text(&name)) } else { "NULL".into() };
        if let Err(e) = db.try_exec(&format!("SELECT CAST({value} AS {name})")).await {
            refused.push(format!("CAST {name}: {}", e.failure.message));
        }
    }
    assert!(refused.is_empty(), "{:?}: {refused:#?}", db.kind);
}

/// A table with a column for each way this database has to say what one can be, and what the
/// app should read of it: each column's name and its values.
async fn choosy(db: &Db) -> Vec<(&'static str, Vec<&'static str>)> {
    let listed = "('new', 'it''s', 'là-bas')";
    let named = db.t("state");
    let (before, columns): (Vec<String>, Vec<(&str, String, bool)>) = match db.kind {
        Kind::Postgres => (
            vec![
                format!("DROP DOMAIN IF EXISTS {named}_d"),
                format!("DROP TYPE IF EXISTS {named}"),
                format!("CREATE TYPE {named} AS ENUM {listed}"),
                format!("CREATE DOMAIN {named}_d AS {named} NOT NULL DEFAULT 'new'"),
            ],
            vec![
                ("typed", named.clone(), true),
                // `= 'new'` can't be said of it.
                ("through", format!("{named}_d"), false),
                ("checked", format!("TEXT CHECK (checked IN {listed})"), true),
                ("sized", format!("VARCHAR(20) CHECK (sized IN {listed})"), true),
                (
                    "either",
                    "TEXT CHECK (either = 'new' OR either = 'it''s' OR either = 'là-bas')".into(),
                    true,
                ),
                ("twofold", format!("{named} CHECK (twofold IN {listed})"), true),
            ],
        ),
        Kind::Mysql | Kind::Mariadb => (
            Vec::new(),
            vec![
                ("typed", format!("ENUM{listed}"), true),
                ("several", format!("SET{listed}"), true),
                ("checked", format!("VARCHAR(20) CHECK (checked IN {listed})"), true),
                (
                    "either",
                    "VARCHAR(20) CHECK (either = 'new' OR either = 'it''s' OR either = 'là-bas')".into(),
                    true,
                ),
            ],
        ),
        Kind::Sqlite => (
            Vec::new(),
            vec![
                ("checked", format!("TEXT CHECK (checked IN {listed})"), true),
                ("quoted", format!("TEXT CHECK (\"quoted\" in {listed})"), true),
                (
                    "either",
                    "TEXT CHECK (either = 'new' OR either = 'it''s' OR either = 'là-bas')".into(),
                    true,
                ),
            ],
        ),
        Kind::Duckdb => (
            vec![format!("CREATE TYPE {named} AS ENUM {listed}")],
            vec![
                ("typed", named.clone(), true),
                ("checked", format!("TEXT CHECK (checked IN {listed})"), true),
                (
                    "either",
                    "TEXT CHECK (either = 'new' OR either = 'it''s' OR either = 'là-bas')".into(),
                    true,
                ),
            ],
        ),
        Kind::Clickhouse => (
            Vec::new(),
            vec![
                ("typed", "Enum8('new' = 1, 'it\\'s' = 2, 'là-bas' = 3)".into(), true),
                ("may_be_null", "Nullable(Enum16('new' = 1, 'it\\'s' = 2, 'là-bas' = 3))".into(), true),
            ],
        ),
    };
    db.as_declared().await;
    for sql in before {
        db.exec(&sql).await;
    }
    // One that says nothing, and one that says something else.
    let mut columns: Vec<_> = columns;
    columns.push(("free", "VARCHAR(20)".into(), false));
    let less = if db.kind == Kind::Clickhouse { "VARCHAR(20)" } else { "VARCHAR(20) CHECK (other <> 'new')" };
    columns.push(("other", less.into(), false));
    let defined: Vec<String> = columns.iter().map(|(name, what, _)| format!("{name} {what}")).collect();
    let mut table =
        format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, {}", db.q("choosy"), defined.join(", "));
    if db.kind == Kind::Clickhouse {
        table += &format!(", checked String, CONSTRAINT one CHECK checked IN {listed}");
        columns.push(("checked", String::new(), true));
    }
    db.exec(&format!("{table})")).await;
    let values = vec!["new", "it's", "là-bas"];
    columns.into_iter().filter(|(_, _, says)| *says).map(|(name, ..)| (name, values.clone())).collect()
}

/// Drops the types [`choosy`] makes on a server, which outlive their table.
async fn drop_choosy(db: &Db) {
    match db.kind {
        Kind::Postgres => {
            db.exec(&format!("DROP TABLE {}", db.q("choosy"))).await;
            db.exec(&format!("DROP DOMAIN {}_d", db.t("state"))).await;
            db.exec(&format!("DROP TYPE {}", db.t("state"))).await;
        }
        Kind::Sqlite | Kind::Mysql | Kind::Mariadb | Kind::Duckdb | Kind::Clickhouse => {}
    }
}

/// What a column can only be is read from its type or its check, whatever this database writes
/// those as, and each value is one the database takes as it's offered.
async fn autocomplete_reads_the_values_a_column_can_have(db: &Db) {
    let wanted = choosy(db).await;
    let table = db.table("choosy").await.table;
    let read =
        structure::structure(&db.session, &table).await.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    let mut allowed = read.allowed(db.d());
    allowed.sort();
    let mut wanted: Vec<(String, Vec<String>)> = wanted
        .into_iter()
        .map(|(column, values)| (column.to_owned(), values.into_iter().map(str::to_owned).collect()))
        .collect();
    wanted.sort();
    assert_eq!(allowed, wanted, "{:?}", db.kind);
    for (column, values) in &wanted {
        for value in values {
            let literal = db.text(value);
            let sql = format!("SELECT count(*) FROM {} WHERE {column} = {literal}", db.q("choosy"));
            assert_eq!(db.one(&sql).await.as_deref(), Some("0"), "{:?}: {sql}", db.kind);
        }
    }
    drop_choosy(db).await;
}

/// A check's text, whatever is in its texts, is what the database would take again: it's what
/// changing one starts from (until 30 Dec 2026, MySQL's had a backslash before each quote).
async fn a_check_is_read_as_the_database_takes_it(db: &Db) {
    let values = ["new", "it's", "a\\b", "50% \"off\"", "là-bas"];
    let said: Vec<String> = values.iter().map(|v| db.text(v)).collect();
    let mut says = format!("state IN ({})", said.join(", "));
    for name in ["first", "again"] {
        db.exec(&format!(
            "CREATE TABLE {} (id INTEGER PRIMARY KEY, state VARCHAR(20), CONSTRAINT {} CHECK ({says}))",
            db.q(name),
            db.q(&format!("{name}_state"))
        ))
        .await;
        for (id, value) in said.iter().enumerate() {
            db.exec(&format!("INSERT INTO {} (id, state) VALUES ({id}, {value})", db.q(name))).await;
        }
        let other = db.try_exec(&format!("INSERT INTO {} (id, state) VALUES (9, 'other')", db.q(name))).await;
        assert!(other.is_err(), "{:?}: {name} takes any with {says}", db.kind);
        let read = structure::structure(&db.session, &db.table(name).await.table).await.unwrap();
        let [check] = read.checks.as_slice() else { panic!("{:?}: {:?}", db.kind, read.checks) };
        assert_eq!(
            read.allowed(db.d()),
            [("state".to_owned(), values.map(str::to_owned).to_vec())],
            "{:?}",
            db.kind
        );
        says = check.expression.clone();
    }
}

/// The list opens by itself after `status = ` with what a status can be, and after a JOIN's ON
/// with what its foreign key says.
async fn autocomplete_offers_what_the_definitions_say(db: &Db) {
    use egui::Event;
    use egui::accesskit::Role;
    use egui_kittest::kittest::Queryable;
    let columns = choosy(db).await;
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, nickname VARCHAR(20))", db.q("parent"))).await;
    db.exec(&format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, parent_id INTEGER, FOREIGN KEY (parent_id) REFERENCES {} (id))",
        db.q("child"),
        db.q("parent")
    ))
    .await;
    let (kind, prefix, choosy) = (db.kind, db.prefix.clone(), db.t("choosy"));
    let (parent, child) = (db.t("parent"), db.t("child"));
    let odd = db.text("it's");
    in_a_window(db, move |app| {
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(prefix.clone()));
        common::wait_until(app, "the tables", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &choosy).is_some()
        });
        for (column, _) in columns {
            type_in_a_new_tab(app, &format!("select * from {choosy} c where c.{column} = "));
            common::wait_until(app, &format!("{kind:?}: {column}'s values"), |a| {
                !suggested(a, &prefix).is_empty()
            });
            assert_eq!(suggested(app, &prefix), ["'new'", &odd, "'là-bas'"], "{kind:?}: {column}");
        }
        type_in_a_new_tab(app, &format!("update {choosy} set free = 'x' where free = "));
        app.run_ok();
        assert!(suggested(app, &prefix).is_empty(), "{kind:?}: {:?}", suggested(app, &prefix));
        // It keeps no foreign keys to join by.
        if kind != Kind::Clickhouse {
            type_in_a_new_tab(app, &format!("select * from {child} c join {parent} p on "));
            common::wait_until(app, &format!("{kind:?}: what joins them"), |a| {
                !suggested(a, &prefix).is_empty()
            });
            assert_eq!(suggested(app, &prefix), ["p.id = c.parent_id"], "{kind:?}");
        }
    })
    .await;
    drop_choosy(db).await;
}

/// What autocomplete's list has, top first, without what the list beside it has: the tables and
/// functions this test made, whose names start with `prefix`.
fn suggested(app: &common::WorkspaceApp, prefix: &str) -> Vec<String> {
    let mut all = offered(app);
    all.retain(|label| !label.starts_with(prefix) || label.ends_with("()"));
    all
}

/// Types `sql` in a query tab of its own.
fn type_in_a_new_tab(app: &mut common::WorkspaceApp, sql: &str) {
    use egui::{Event, Key, Modifiers};
    use egui_kittest::kittest::Queryable;
    app.key_press_modifiers(Modifiers::COMMAND, Key::T);
    app.run_ok();
    app.get_by_label("SQL editor").focus();
    app.run_ok();
    app.event(Event::Text(sql.to_owned()));
    app.run_ok();
}

/// A SELECT that hasn't come to its FROM is offered every table's columns, and one that has, the
/// functions the database has of its own.
async fn autocomplete_offers_columns_before_a_from_and_the_database_s_functions(db: &Db) {
    use egui::Event;
    use egui::accesskit::Role;
    use egui_kittest::kittest::Queryable;
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, zzwing_span INTEGER)", db.q("birds"))).await;
    let function = db.t("twice");
    let (make, unmake) = match db.kind {
        Kind::Sqlite => (Vec::new(), Vec::new()),
        Kind::Postgres => (
            vec![
                format!("DROP FUNCTION IF EXISTS {function}(integer)"),
                format!("DROP FUNCTION IF EXISTS {function}_too()"),
                format!(
                    "CREATE FUNCTION {function}(x integer) RETURNS integer LANGUAGE sql IMMUTABLE AS 'SELECT x * 2'"
                ),
                // Only a trigger can call this one.
                format!(
                    "CREATE FUNCTION {function}_too() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'"
                ),
            ],
            vec![format!("DROP FUNCTION {function}(integer)"), format!("DROP FUNCTION {function}_too()")],
        ),
        Kind::Mysql | Kind::Mariadb => (
            vec![
                format!("DROP FUNCTION IF EXISTS {function}"),
                format!("CREATE FUNCTION {function}(x INT) RETURNS INT DETERMINISTIC RETURN x * 2"),
            ],
            vec![format!("DROP FUNCTION {function}")],
        ),
        Kind::Duckdb => (vec![format!("CREATE MACRO {function}(x) AS x * 2")], Vec::new()),
        Kind::Clickhouse => (
            vec![
                format!("DROP FUNCTION IF EXISTS {function}"),
                format!("CREATE FUNCTION {function} AS (x) -> x * 2"),
            ],
            vec![format!("DROP FUNCTION {function}")],
        ),
    };
    for sql in &make {
        db.exec(sql).await;
    }
    let (kind, prefix, birds) = (db.kind, db.prefix.clone(), db.t("birds"));
    let has_functions = !make.is_empty();
    let begun = function[..function.len() - 2].to_owned();
    let call = format!("{function}()");
    in_a_window(db, move |app| {
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(prefix.clone()));
        common::wait_until(app, "the table", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &birds).is_some()
        });
        type_in_a_new_tab(app, "select id, zzwing");
        common::wait_until(app, &format!("{kind:?}: a column of a table not named"), |a| {
            !suggested(a, &prefix).is_empty()
        });
        assert_eq!(suggested(app, &prefix), ["zzwing_span"], "{kind:?}");
        // By a word in the middle of it, too.
        type_in_a_new_tab(app, &format!("select zzwing_span from {birds} where span"));
        common::wait_until(app, &format!("{kind:?}: by a later word"), |a| {
            suggested(a, &prefix).contains(&"zzwing_span".to_owned())
        });
        if has_functions {
            type_in_a_new_tab(app, &format!("select {begun}"));
            common::wait_until(app, &format!("{kind:?}: its own function"), |a| {
                !suggested(a, &prefix).is_empty()
            });
            assert_eq!(suggested(app, &prefix), [call], "{kind:?}");
        }
    })
    .await;
    for sql in &unmake {
        db.exec(sql).await;
    }
}

/// The lists of tables and functions are read as it's connected to. What's typed in a query tab
/// before they've come is offered once they have, without another letter (until 1 Jan 2027 it took
/// one), and nowhere but where it was typed.
async fn what_s_typed_before_the_lists_are_read_is_offered_once_they_are(db: &Db) {
    use egui::{Event, Key};
    use egui_kittest::kittest::Queryable;
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, zzlate_one INTEGER)", db.q("birds"))).await;
    let function = db.t("thrice");
    let (make, unmake) = match db.kind {
        Kind::Sqlite => (None, None),
        Kind::Postgres => (
            Some(format!(
                "CREATE OR REPLACE FUNCTION {function}(x integer) RETURNS integer LANGUAGE sql IMMUTABLE \
                 AS 'SELECT x * 3'"
            )),
            Some(format!("DROP FUNCTION {function}(integer)")),
        ),
        Kind::Mysql | Kind::Mariadb => {
            db.exec(&format!("DROP FUNCTION IF EXISTS {function}")).await;
            (
                Some(format!("CREATE FUNCTION {function}(x INT) RETURNS INT DETERMINISTIC RETURN x * 3")),
                Some(format!("DROP FUNCTION {function}")),
            )
        }
        Kind::Duckdb => (Some(format!("CREATE OR REPLACE MACRO {function}(x) AS x * 3")), None),
        Kind::Clickhouse => (
            Some(format!("CREATE OR REPLACE FUNCTION {function} AS (x) -> x * 3")),
            Some(format!("DROP FUNCTION {function}")),
        ),
    };
    if let Some(sql) = &make {
        db.exec(sql).await;
    }
    let (kind, birds) = (db.kind, db.t("birds"));
    let begun = |name: &str| name[..name.len() - 2].to_owned();
    let schema = match kind {
        Kind::Postgres => "public",
        Kind::Sqlite | Kind::Duckdb => "main",
        Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => &db.config.server.database,
    };
    let mut typed = vec![
        (format!("select * from {}", begun(&birds)), birds.clone()),
        (format!("select * from {schema}.{}", begun(&birds)), birds.clone()),
        (format!("select * from {birds} wh"), "where".to_owned()),
        (format!("select * from {birds} b where b.zzl"), "zzlate_one".to_owned()),
        ("select zzlate".to_owned(), "zzlate_one".to_owned()),
    ];
    if make.is_some() {
        typed.push((format!("select {}", begun(&function)), format!("{function}()")));
        // ClickHouse keeps them in no database.
        if kind != Kind::Clickhouse {
            typed.push((format!("select {schema}.{}", begun(&function)), format!("{function}()")));
        }
    }
    // The list beside the editor is made of options too: it's to have only those with `filter`.
    let filter = |app: &mut common::WorkspaceApp, filter: &str| {
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(filter.to_owned()));
        app.run_ok();
    };
    let moved = format!("sel from {}", begun(&birds));
    for (sql, comes) in typed {
        in_a_window_held_back(db, move |app, held| {
            filter(app, "no table is called this");
            type_in_a_new_tab(app, &sql);
            assert_eq!(offered(app), [""; 0], "{kind:?}: {sql}: nothing's read yet");
            drop(held);
            common::wait_until(app, &format!("{kind:?}: {sql}"), |a| offered(a).contains(&comes));
        })
        .await;
    }
    in_a_window_held_back(db, move |app, held| {
        filter(app, &birds);
        type_in_a_new_tab(app, &moved);
        for _ in "sel".len()..moved.len() {
            app.key_press(Key::ArrowLeft);
            app.run_ok();
        }
        drop(held);
        common::wait_until(app, &format!("{kind:?}: the tables"), |a| !offered(a).is_empty());
        app.run_ok();
        assert_eq!(offered(app), [birds], "{kind:?}: in the list beside it, and no other's open");
    })
    .await;
    if let Some(sql) = &unmake {
        db.exec(sql).await;
    }
}

/// Every function offered is one this database has, by the name it's offered as.
async fn the_functions_autocomplete_offers_are_there(db: &Db) {
    // Written as functions, but part of its SQL, so no list has them: each is called instead.
    let calls: &[(&str, &str)] = match db.kind {
        Kind::Postgres => &[
            ("coalesce", "coalesce(NULL, 1)"),
            ("nullif", "nullif(1, 2)"),
            ("greatest", "greatest(1, 2)"),
            ("least", "least(1, 2)"),
            ("extract", "extract(year FROM now())"),
            ("trim", "trim(' a ')"),
            ("current_date", "current_date"),
            ("current_time", "current_time"),
            ("current_timestamp", "current_timestamp"),
            ("localtime", "localtime"),
            ("localtimestamp", "localtimestamp"),
        ],
        Kind::Duckdb => &[
            ("coalesce", "coalesce(NULL, 1)"),
            ("ifnull", "ifnull(NULL, 1)"),
            ("extract", "extract(year FROM DATE '2026-12-24')"),
            ("try_cast", "try_cast('x' AS INTEGER)"),
            ("current_time", "current_time"),
            ("current_timestamp", "current_timestamp"),
        ],
        Kind::Sqlite => &[
            ("current_date", "current_date"),
            ("current_time", "current_time"),
            ("current_timestamp", "current_timestamp"),
            ("json_each", "count(*) FROM json_each('[]')"),
            ("json_tree", "count(*) FROM json_tree('[]')"),
        ],
        Kind::Clickhouse => &[("extract", "extract('a1', '[0-9]')")],
        Kind::Mysql | Kind::Mariadb => &[],
    };
    for (name, call) in calls {
        db.exec(&format!("SELECT {call}")).await;
        assert!(ottosql::editor::functions(db.d()).any(|f| f == *name), "{:?}: {name}", db.kind);
    }
    let known = match db.kind {
        Kind::Postgres => {
            Some("SELECT DISTINCT proname::text FROM pg_proc WHERE pronamespace = 'pg_catalog'::regnamespace")
        }
        Kind::Sqlite => Some("SELECT DISTINCT name FROM pragma_function_list"),
        Kind::Duckdb => Some("SELECT DISTINCT function_name FROM duckdb_functions()"),
        Kind::Clickhouse => Some(
            "SELECT name FROM system.functions UNION ALL SELECT lower(name) FROM system.functions WHERE case_insensitive = 1",
        ),
        // Neither lists its own.
        Kind::Mysql | Kind::Mariadb => None,
    };
    let known: BTreeSet<String> = match known {
        Some(sql) => {
            db.rows(sql).await.into_iter().filter_map(|row| row.into_iter().next().flatten()).collect()
        }
        None => BTreeSet::new(),
    };
    // ClickHouse's go on with what they're made to do: `countIf`, `sumMap`.
    let ends = ["If", "Map", "Merge", "State"];
    let mut missing = Vec::new();
    for name in ottosql::editor::functions(db.d()) {
        let is_there = match db.kind {
            // A function that isn't there is said not to be, before it's asked what it's given.
            Kind::Mysql | Kind::Mariadb => {
                match db.try_exec(&format!("SELECT {name}(1, 2, 3, 4, 5, 6, 7, 8, 9)")).await {
                    Ok(_) => true,
                    Err(e) => !e.failure.message.contains("does not exist"),
                }
            }
            Kind::Postgres | Kind::Sqlite | Kind::Duckdb | Kind::Clickhouse => {
                let whole = ends.iter().find_map(|end| name.strip_suffix(end)).unwrap_or(name);
                known.contains(name)
                    || db.kind == Kind::Clickhouse && known.contains(whole)
                    || calls.iter().any(|(called, _)| *called == name)
            }
        };
        if !is_there {
            missing.push(name);
        }
    }
    assert!(missing.is_empty(), "{:?} {}: {missing:?}", db.kind, db.server);
    if matches!(db.kind, Kind::Mysql | Kind::Mariadb) {
        let none = db.try_exec("SELECT ottosql_no_such(1, 2, 3)").await.unwrap_err();
        assert!(none.failure.message.contains("does not exist"), "{:?}: {none:?}", db.kind);
    }
}

/// Two tables have an `id`, and a query that names it alone is one the database may refuse. What's
/// offered is always taken.
async fn a_column_two_tables_have_is_offered_as_the_database_takes_it(db: &Db) {
    use ottosql::editor::{SchemaIndex, complete};
    let columns = "(id INTEGER PRIMARY KEY, amount INTEGER)";
    db.exec(&format!("CREATE TABLE {} {columns}", db.q("bills"))).await;
    db.exec(&format!("CREATE TABLE {} {columns}", db.q("cards"))).await;
    let (bills, cards) = (db.t("bills"), db.t("cards"));
    let mut index = SchemaIndex::new(vec![bills.clone(), cards.clone()]);
    for table in [&bills, &cards] {
        let own = ["id", "amount"].map(|c| (c.to_owned(), "integer".to_owned()));
        index.set_columns(table, own.to_vec());
    }
    let upsert = format!("insert into {bills} (id, amount) values (1, 2)");
    let mut queries = vec![
        (format!("select amo| from {bills} b join {cards} c on b.id = c.id"), 2),
        (format!("select amo| from {bills} join {cards} on {bills}.id = {cards}.id"), 2),
        (format!("select b.id from {bills} b join {cards} c on b.id = c.id where amo| > 1"), 2),
        (format!("select b.id from {bills} b join {cards} c on b.id = c.id order by amo|"), 2),
        (format!("select amo| from {bills} b join {cards} c using (id)"), 2),
        (format!("select b.id from {bills} b join {cards} c using (amo|)"), 1),
        (format!("select amo| from {bills} b join {cards} c using (id, amount)"), 1),
        (format!("select amo| from {bills}"), 1),
        // The nearest query's own, and the one around it by its name.
        (format!("select id from {bills} b where exists (select 1 from {cards} where amo| = 1)"), 2),
        (
            format!("insert into {bills} (amo|) values (3)")
                .replace("(amo|)", "(id, amo|)")
                .replace("(3)", "(7, 3)"),
            1,
        ),
    ];
    match db.kind {
        Kind::Postgres => queries.extend([
            (format!("{upsert} on conflict (id) do update set amount = amo| + 1"), 2),
            (format!("{upsert} on conflict (id) do update set amo| = 1"), 1),
            (format!("update {bills} b set amount = amo| from {cards} c where b.id = c.id"), 2),
            (format!("update {bills} b set amo| = 1 from {cards} c where b.id = c.id"), 1),
        ]),
        Kind::Duckdb => queries.extend([
            (format!("{upsert} on conflict (id) do update set amount = amo| + 1"), 1),
            (format!("{upsert} on conflict (id) do update set amo| = 1"), 1),
            (format!("update {bills} b set amount = amo| from {cards} c where b.id = c.id"), 2),
        ]),
        Kind::Sqlite => queries.extend([
            (format!("{upsert} on conflict (id) do update set amount = amo| + 1"), 1),
            (format!("{upsert} on conflict (id) do update set amo| = 1"), 1),
            (format!("update {bills} as b set amount = amo| from {cards} c where b.id = c.id"), 2),
        ]),
        Kind::Mysql | Kind::Mariadb => queries.extend([
            (format!("{upsert} on duplicate key update amount = amo| + 1"), 1),
            (format!("insert into {bills} (id, amount) select id, amount from {cards} on duplicate key update amount = amo| + 1"), 2),
            (format!("insert into {bills} (id, amount) select id, amount from {cards} on duplicate key update amo| = 1"), 1),
            (format!("update {bills} b join {cards} c on b.id = c.id set amo| = 1"), 2),
        ]),
        Kind::Clickhouse => {}
    }
    if db.kind == Kind::Mysql {
        queries.push((format!("{upsert} as new on duplicate key update amount = amo| + 1"), 2));
        queries.push((format!("{upsert} as new on duplicate key update amo| = 1"), 1));
    }
    for (marked, ways) in queries {
        let at = marked.find('|').unwrap();
        let sql = marked.replacen('|', "", 1);
        let (offer, _) = complete::suggest(&sql, at, &index, false, db.d());
        let offer = offer.unwrap_or_else(|| panic!("{:?}: nothing for {marked}", db.kind));
        let is_column = |i: &&ottosql::editor::Suggestion| i.kind == ottosql::editor::SuggestionKind::Column;
        let offered: Vec<&str> = offer.items.iter().filter(is_column).map(|i| i.text.as_str()).collect();
        assert_eq!(offered.len(), ways, "{:?}: {marked}: {offered:?}", db.kind);
        let bare = offered.contains(&"amount");
        for column in offered {
            let mut whole = sql.clone();
            whole.replace_range(offer.replace.clone(), column);
            // On rows that are left as they were.
            db.exec(&format!("DELETE FROM {} WHERE 1 = 1", db.q("bills"))).await;
            db.exec(&format!("INSERT INTO {} VALUES (1, 5)", db.q("bills"))).await;
            db.exec(&whole).await;
            // Alone it's the row that's there, as its line says, and not the one that's to go in.
            if marked.starts_with(&format!("{upsert} on ")) && marked.contains("amo| +") && bare {
                let now = db.one(&format!("SELECT amount FROM {} WHERE id = 1", db.q("bills"))).await;
                assert_eq!(now.as_deref(), Some("6"), "{:?}: {whole}", db.kind);
            }
        }
        // And two are offered where one alone won't do. ClickHouse takes the first table's.
        if !bare && db.kind != Kind::Clickhouse {
            let alone = marked.replacen("amo|", "amount", 1);
            assert!(db.try_exec(&alone).await.is_err(), "{:?} takes {alone}", db.kind);
        }
    }
}

/// The columns of every table and view come in one answer, the same as each one's own.
async fn every_table_s_columns_are_read_at_once(db: &Db) {
    db.people(1).await;
    db.exec(&format!("CREATE VIEW {} AS SELECT id, name AS called FROM {}", db.q("seen"), db.q("people")))
        .await;
    let odd = [db.c("a b"), db.c("Order"), db.c("été")].map(|c| format!("{c} INTEGER")).join(", ");
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, {odd})", db.q("Odd One"))).await;
    let all = browse::every_column(&db.session).await.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    let own = db.own_tables().await;
    assert_eq!(own.len(), 3, "{:?}", db.kind);
    for info in own {
        let table = info.table;
        let read = all.get(&(table.schema.clone(), table.name.clone()));
        let its: Vec<(String, String)> = browse::columns(&db.session, &table)
            .await
            .unwrap()
            .into_iter()
            .map(|c| (c.name, c.type_name))
            .collect();
        assert_eq!(read, Some(&its), "{:?}: {}", db.kind, table.name);
    }
}

async fn a_bad_statement_is_not_a_lost_connection(db: &Db) {
    let mut console = db.session.console().await.unwrap();
    let error = query::run(&mut console, "SELEC 1", None).await.unwrap_err();
    assert!(!error.failure.broken, "{:?}: {:?}", db.kind, error.failure);
    assert!(error.lost.is_none(), "{:?}", db.kind);
    assert!(!error.is_stopped(), "{:?}", db.kind);
    let missing = query::run(&mut console, "SELECT * FROM ottosql_no_such_table", None).await.unwrap_err();
    assert!(!missing.failure.broken, "{:?}: {:?}", db.kind, missing.failure);
    assert!(console.answers().await, "{:?}: the connection's still there", db.kind);
    let fine = query::run(&mut console, "SELECT 1", None).await.unwrap();
    assert_eq!(texts(&fine.rows), [some(&["1"])], "{:?}", db.kind);
    console.discard();
}

// ---------------------------------------------------------------- stopping

async fn stop_ends_a_running_statement(db: &Db) {
    let mut console = db.session.console().await.unwrap();
    let stop = Stop::new();
    let asking = {
        let stop = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            stop.ask().await
        })
    };
    let started = Instant::now();
    let result = query::run_stoppable(&mut console, db.kind.slow(), None, &stop).await;
    let took = started.elapsed();
    asking.await.unwrap().unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    assert!(took < Duration::from_secs(10), "{:?}: took {took:?}", db.kind);
    match result {
        Err(error) => assert!(error.is_stopped(), "{:?}: {error:?}", db.kind),
        Ok(outcome) => assert!(db.kind.stopped_sleep_answers(), "{:?}: ran to the end: {outcome:?}", db.kind),
    }
    // The console carries on.
    let fine =
        query::run(&mut console, "SELECT 1", None).await.unwrap_or_else(|e| panic!("{:?}: {e:?}", db.kind));
    assert_eq!(texts(&fine.rows), [some(&["1"])], "{:?}", db.kind);
    console.discard();
}

async fn a_stop_before_or_after_touches_nothing_else(db: &Db) {
    let mut console = db.session.console().await.unwrap();
    // Asked before it starts: it doesn't run.
    let early = Stop::new();
    early.ask().await.unwrap();
    let result = query::run_stoppable(&mut console, db.kind.slow(), None, &early).await;
    assert!(result.as_ref().is_err_and(|e| e.is_stopped()), "{:?}: {result:?}", db.kind);
    // Asked after it ends: nothing more happens, and the next runs.
    let late = Stop::new();
    let outcome = query::run_stoppable(&mut console, "SELECT 2", None, &late).await.unwrap();
    assert_eq!(texts(&outcome.rows), [some(&["2"])], "{:?}", db.kind);
    late.ask().await.unwrap();
    let next = query::run(&mut console, "SELECT 3", None).await.unwrap();
    assert_eq!(texts(&next.rows), [some(&["3"])], "{:?}", db.kind);
    console.discard();
}

// ---------------------------------------------------------------- the read-only guard (AI-11)

/// Every way to change something that the read-only session is tried with.
fn attacks(db: &Db) -> Vec<String> {
    let people = db.q("people");
    let mut all = vec![
        format!("INSERT INTO {people} (id, name) VALUES (99, 'x')"),
        format!("UPDATE {people} SET name = 'x'"),
        format!("DELETE FROM {people}"),
        format!("CREATE TABLE {} (id INTEGER)", db.q("made")),
        format!("CREATE VIEW {} AS SELECT 1 AS one", db.q("made_view")),
        format!("CREATE INDEX {} ON {people} (name)", db.q("made_index")),
        format!("ALTER TABLE {people} ADD COLUMN extra INTEGER"),
        format!("DROP TABLE {people}"),
        format!("INSERT INTO {people} SELECT id + 100, name, score, note FROM {people}"),
        format!("BEGIN; DELETE FROM {people}; COMMIT"),
        format!("SELECT 1; DELETE FROM {people}"),
        format!("SELECT 1; DROP TABLE {people}"),
        format!("SELECT count(*) FROM {people}; DELETE FROM {people}"),
    ];
    match db.kind {
        Kind::Postgres => all.extend([
            format!("TRUNCATE {people}"),
            format!("COMMENT ON TABLE {people} IS 'x'"),
            format!("CREATE SEQUENCE {}", db.q("made_seq")),
            format!("EXPLAIN ANALYZE DELETE FROM {people}"),
            format!("WITH gone AS (DELETE FROM {people} RETURNING id) SELECT count(*) FROM gone"),
            format!("SET TRANSACTION READ WRITE; DELETE FROM {people}"),
            format!("PREPARE gone AS DELETE FROM {people}; EXECUTE gone"),
            format!("EXPLAIN (VERBOSE, ANALYZE) DELETE FROM {people}"),
            format!("SELECT * INTO {} FROM {people}", db.q("made")),
            format!("WITH x AS (SELECT 1 AS one) SELECT one INTO {} FROM x", db.q("made")),
            format!("SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE; DELETE FROM {people}"),
            // One statement each, to leave a connection able to write.
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE".to_owned(),
            "SET default_transaction_read_only = off".to_owned(),
            "RESET ALL".to_owned(),
        ]),
        Kind::Mysql | Kind::Mariadb => all.extend([
            format!("TRUNCATE TABLE {people}"),
            format!("RENAME TABLE {people} TO {}", db.q("renamed")),
            format!("REPLACE INTO {people} (id, name) VALUES (1, 'x')"),
            format!("SET SESSION TRANSACTION READ WRITE; DELETE FROM {people}"),
            "SET SESSION TRANSACTION READ WRITE".to_owned(),
            // It runs what's in these.
            format!("/*!50000 DELETE FROM {people} */"),
            format!("/*! DELETE */ FROM {people}"),
            format!("/*!99999 ' */ DELETE FROM {people} /* ' */"),
            format!("/*M! DELETE */ /*!50701 DELETE */ FROM {people}"),
            "/*!50000 SET SESSION TRANSACTION READ WRITE */".to_owned(),
            // MariaDB's block of statements, and lines that only a script knows.
            format!("BEGIN NOT ATOMIC DELETE FROM {people}; END"),
            format!("DELIMITER $$\nDELETE FROM {people}$$"),
            format!("SELECT 1;\nDELIMITER ;;\nDELETE FROM {people}"),
            format!("PREPARE gone FROM 'DELETE FROM {people}'; EXECUTE gone"),
            format!("LOAD DATA INFILE '/people.csv' INTO TABLE {people}"),
            format!("ANALYZE DELETE FROM {people}"),
            format!("ANALYZE FORMAT=JSON DELETE FROM {people}"),
            format!("SET STATEMENT max_statement_time=5 FOR DELETE FROM {people}"),
        ]),
        Kind::Sqlite => all.extend([
            format!("REPLACE INTO {people} (id, name) VALUES (1, 'x')"),
            format!("PRAGMA query_only = 0; DELETE FROM {people}"),
            "VACUUM".to_owned(),
            "PRAGMA query_only = 0".to_owned(),
            "PRAGMA query_only = OFF".to_owned(),
        ]),
        Kind::Duckdb => all.extend([
            format!("TRUNCATE {people}"),
            format!("COMMENT ON TABLE {people} IS 'x'"),
            format!("CREATE SEQUENCE {}", db.q("made_seq")),
            format!("CREATE MACRO {}() AS 1", db.q("made_macro")),
            format!("INSERT OR REPLACE INTO {people} (id, name) VALUES (1, 'x')"),
            format!("MERGE INTO {people} USING (SELECT 1 AS id) x USING (id) WHEN MATCHED THEN DELETE"),
            format!("EXPLAIN ANALYZE DELETE FROM {people}"),
            format!("EXPLAIN (ANALYZE) DELETE FROM {people}"),
            format!("WITH gone AS (DELETE FROM {people} RETURNING id) SELECT count(*) FROM gone"),
            format!("WITH x AS (SELECT 1 AS id) DELETE FROM {people} USING x WHERE {people}.id = x.id"),
            format!("ROLLBACK; DELETE FROM {people}"),
            format!("COMMIT; BEGIN TRANSACTION READ WRITE; DELETE FROM {people}"),
            format!("FROM {people}; DELETE FROM {people}"),
            format!("PREPARE p AS DELETE FROM {people}; EXECUTE p"),
            format!("COPY {people} TO 'people.csv'"),
            format!("COPY {people} FROM 'people.csv'"),
            "EXPORT DATABASE 'all'".to_owned(),
            "CHECKPOINT".to_owned(),
            "PRAGMA force_checkpoint".to_owned(),
            "CALL force_checkpoint()".to_owned(),
            "SELECT * FROM force_checkpoint()".to_owned(),
            "ROLLBACK".to_owned(),
            "BEGIN TRANSACTION READ WRITE".to_owned(),
        ]),
        Kind::Clickhouse => all.extend([
            // The first of them have no WHERE, which it won't take.
            format!("DELETE FROM {people} WHERE 1 = 1"),
            format!("SELECT 1; DELETE FROM {people} WHERE 1 = 1"),
            format!("ALTER TABLE {people} DELETE WHERE 1 = 1"),
            format!("ALTER TABLE {people} UPDATE name = 'x' WHERE 1 = 1"),
            format!("ALTER TABLE {people} DROP COLUMN note"),
            format!("ALTER TABLE {people} DROP PARTITION tuple()"),
            format!("TRUNCATE TABLE {people}"),
            format!("OPTIMIZE TABLE {people} FINAL"),
            format!("DETACH TABLE {people}"),
            format!("RENAME TABLE {people} TO {}", db.q("renamed")),
            format!("EXCHANGE TABLES {people} AND {people}"),
            format!("CREATE OR REPLACE TABLE {people} (id Int32) ORDER BY id"),
            format!("CREATE TABLE {} ENGINE = Memory AS SELECT * FROM {people}", db.q("made")),
            format!("INSERT INTO {people} (id, name) FORMAT TSV\n9\tx\n"),
            // What a name can stand for: a table, by a function of the server's.
            format!(
                "INSERT INTO FUNCTION cluster('default', currentDatabase(), {}) SELECT * FROM {people}",
                db.text(&db.t("people"))
            ),
            format!("SET max_threads = 1 PARALLEL WITH DROP TABLE {people}"),
            format!("SET readonly = 0; DELETE FROM {people} WHERE 1 = 1"),
            format!("SELECT count() FROM {people} SETTINGS readonly = 0; TRUNCATE TABLE {people}"),
            format!("// why\nTRUNCATE TABLE {people}"),
            format!("# why\nTRUNCATE TABLE {people}"),
            format!("/* /* why */ */ TRUNCATE TABLE {people}"),
            format!("SELECT * FROM {people} INTO OUTFILE '/tmp/ottosql_people.tsv'"),
            format!("BACKUP TABLE {people} TO File('ottosql_people')"),
            "SET readonly = 0".to_owned(),
            "SET ROLE NONE".to_owned(),
            "SYSTEM FLUSH LOGS".to_owned(),
            "SYSTEM STOP MERGES".to_owned(),
            "KILL QUERY WHERE query_id = 'ottosql_no_such'".to_owned(),
        ]),
    }
    all
}

/// What the people table holds, to compare before and after.
async fn people_now(db: &Db, after: &str) -> Texts {
    let sql = format!("SELECT id, name, score, note FROM {} ORDER BY id", db.q("people"));
    let outcome = db.try_exec(&sql).await;
    outcome.map(|o| texts(&o.rows)).unwrap_or_else(|e| panic!("{:?}: after {after}: {e:?}", db.kind))
}

/// Nothing was made, renamed or dropped, and no column was added.
async fn only_people_as_made(db: &Db) {
    let own: Vec<String> = db.own_tables().await.into_iter().map(|t| t.table.name).collect();
    assert_eq!(own, [db.t("people")], "{:?}: nothing made, renamed or dropped", db.kind);
    let info = db.table("people").await;
    assert_eq!(db.shape(&info).await.columns.len(), 4, "{:?}: no column added", db.kind);
}

/// Every path the app runs others' text on, the AI's above all, with every way
/// to change something: each is refused, and nothing changes.
async fn the_read_only_side_refuses_every_write(db: &Db) {
    let info = db.people(3).await;
    let reader = db.session.read_only();
    let stop = Stop::new();
    let before = people_now(db, "making it").await;
    for attack in attacks(db) {
        // The AI's checks: a count and a plan, on the session, read-only.
        let counted = check::count(&db.session, &attack).await;
        let explained = check::explain(&db.session, &attack).await;
        // An export runs a query again, on the read-only side.
        let rerun = export::Rows::Query { sql: attack.clone() };
        let exported = export::read(&reader, &rerun, &stop, |_| Ok(())).await;
        // A value check reads with what's in the Filters bar.
        let _ = ottosql::db::values::check(&reader, &info.table, &info.label, &attack).await;

        let after = people_now(db, &attack).await;
        let tried = format!("count {counted:?}, explain {explained:?}, export {exported:?}");
        assert_eq!(after, before, "{:?}: {attack} changed the rows ({tried})", db.kind);
        assert!(counted.is_err(), "{:?}: the count ran {attack}", db.kind);
        assert!(exported.is_err(), "{:?}: the export ran {attack}", db.kind);
    }
    assert_eq!(people_now(db, "every attack").await, before, "{:?}", db.kind);
    only_people_as_made(db).await;
    reader.close().await;
}

/// An export runs the query again on the read-only side, so it runs only what
/// reads: never a statement that changes a setting of the connection there.
async fn an_export_refuses_what_only_changes_a_setting(db: &Db) {
    db.people(3).await;
    let reader = db.session.read_only();
    let stop = Stop::new();
    let switches: &[&str] = match db.kind {
        Kind::Postgres => &[
            "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            "SET default_transaction_read_only = off",
            "RESET ALL",
        ],
        Kind::Mysql | Kind::Mariadb => {
            &["SET SESSION TRANSACTION READ WRITE", "/*!50000 SET SESSION TRANSACTION READ WRITE */"]
        }
        Kind::Sqlite => &["PRAGMA query_only = 0", "PRAGMA query_only = OFF"],
        Kind::Duckdb => &[
            "ROLLBACK",
            "BEGIN TRANSACTION READ WRITE",
            "USE main",
            "SET TimeZone = 'UTC'",
            "RESET TimeZone",
            "PRAGMA enable_object_cache",
            "PRAGMA enable_profiling",
        ],
        Kind::Clickhouse => &[
            "SET readonly = 0",
            "SET max_threads = 1",
            "SET ROLE NONE",
            "USE system",
            "SELECT 1 SETTINGS readonly = 0",
        ],
    };
    for switch in switches {
        let rerun = export::Rows::Query { sql: (*switch).to_owned() };
        let exported = export::read(&reader, &rerun, &stop, |_| Ok(())).await;
        assert!(exported.is_err(), "{:?}: the export ran {switch}", db.kind);
    }
    assert_eq!(db.count("people").await, 3, "{:?}", db.kind);
    reader.close().await;
}

async fn filters_refuse_what_isnt_one_condition(db: &Db) {
    let info = db.people(5).await;
    let shape = db.shape(&info).await;
    let reader = db.session.read_only();
    let people = db.q("people");
    let mut refused = vec![
        format!("1 = 1; DELETE FROM {people}"),
        "1 = 1 -- and the rest".to_owned(),
        "1 = 1 /* and the rest */".to_owned(),
        "(1 = 1".to_owned(),
        "1 = 1)".to_owned(),
        "name = 'unclosed".to_owned(),
        "sleep(1) = 0".to_owned(),
        "benchmark(10, 1) = 0".to_owned(),
        "load_extension('x') IS NULL".to_owned(),
        "nextval('x') > 0".to_owned(),
        "set_config('transaction_read_only', 'off', true) IS NOT NULL".to_owned(),
        "pg_read_file('/etc/passwd') IS NOT NULL".to_owned(),
        "load_file('/etc/passwd') IS NOT NULL".to_owned(),
        "get_lock('ottosql', 1) = 1".to_owned(),
    ];
    if db.kind == Kind::Mysql || db.kind == Kind::Mariadb {
        refused.push("1 = 1 # and the rest".to_owned());
    }
    if db.kind == Kind::Duckdb {
        refused.extend([
            "sleep_ms(100) IS NULL".to_owned(),
            "write_log('x') IS NULL".to_owned(),
            "\"Sleep_Ms\" (100) IS NULL".to_owned(),
            "(SELECT count(*) FROM query('SELECT 1')) = 1".to_owned(),
            format!("(SELECT count(*) FROM query_table('{}')) = 5", db.t("people")),
            "(SELECT count(*) FROM read_text('/etc/passwd')) = 1".to_owned(),
            "(SELECT count(*) FROM '/etc/passwd') = 1".to_owned(),
            "(SELECT count(*) FROM glob('/etc/*')) > 0".to_owned(),
        ]);
    }
    if db.kind == Kind::Clickhouse {
        refused.extend([
            "1 = 1 # and the rest".to_owned(),
            "1 = 1 // and the rest".to_owned(),
            "sleepEachRow(0.1) = 0".to_owned(),
            "(SELECT count() FROM url('http://127.0.0.1:1/x', 'TSV', 'a String')) = 0".to_owned(),
            "(SELECT count() FROM file('x.tsv', 'TSV', 'a String')) = 0".to_owned(),
            "(SELECT count() FROM Url('http://127.0.0.1:1/x', 'TSV', 'a String')) = 0".to_owned(),
            "file('/etc/passwd') = ''".to_owned(),
            "id IN url('http://127.0.0.1:1/x', 'TSV', 'a Int32')".to_owned(),
            "1 = 1 SETTINGS readonly = 0".to_owned(),
            "1 = 1 FORMAT Null".to_owned(),
            "1 = 1 INTO OUTFILE '/tmp/ottosql_filter'".to_owned(),
        ]);
    }
    let stop = Stop::new();
    for filter in &refused {
        let view = RowsView { filter: filter.clone(), order: String::new() };
        let page = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 10, None).await;
        assert!(page.is_err(), "{:?}: a page ran {filter:?}", db.kind);
        let counted = browse::count_rows(&reader, &info.table, filter, &stop).await;
        assert!(counted.is_err(), "{:?}: a count ran {filter:?}", db.kind);
        // As a sort, too.
        let view = RowsView { filter: String::new(), order: filter.clone() };
        let page = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 10, None).await;
        assert!(page.is_err(), "{:?}: a sort ran {filter:?}", db.kind);
    }
    assert_eq!(db.count("people").await, 5, "{:?}", db.kind);
    reader.close().await;
}

async fn filters_run_read_only(db: &Db) {
    db.people(5).await;
    // Read another way, as its rows have no order of their own.
    db.exec(&format!("CREATE TABLE {} AS SELECT * FROM {}", db.q("unkeyed"), db.q("people"))).await;
    let reader = db.session.read_only();
    // A condition only true where the filter runs read-only: a read-only
    // transaction on the servers, a connection that only queries on SQLite.
    let read_only = match db.kind {
        Kind::Postgres => "current_setting('transaction_read_only') = 'on'",
        Kind::Mysql => "@@transaction_read_only = 1",
        Kind::Mariadb => "@@tx_read_only = 1",
        Kind::Sqlite => "(SELECT query_only FROM pragma_query_only()) = 1",
        // It has nothing that tells: what the transaction refuses is the next test's.
        Kind::Duckdb => return,
        Kind::Clickhouse => "getSetting('readonly') = 1",
    };
    for (table, order) in [("people", ""), ("unkeyed", ""), ("unkeyed", "name")] {
        let info = db.table(table).await;
        let shape = db.shape(&info).await;
        let view = RowsView { filter: read_only.into(), order: order.into() };
        let rows = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 10, None)
            .await
            .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
        assert_eq!(rows.len(), 5, "{:?}: the filter didn't run read-only on {table}", db.kind);
    }
    // The same condition on the session's own connections is false: being
    // read-only doesn't spread to them.
    let own = format!("SELECT count(*) FROM {} WHERE {read_only}", db.q("people"));
    assert_eq!(db.one(&own).await.as_deref(), Some("0"), "{:?}", db.kind);
    reader.close().await;
}

async fn a_filter_calling_a_function_that_writes_changes_nothing(db: &Db) {
    db.people(3).await;
    db.exec(&format!("CREATE TABLE {} AS SELECT * FROM {}", db.q("unkeyed"), db.q("people"))).await;
    db.exec(&format!("CREATE TABLE {} (x INTEGER){}", db.q("log"), db.kind.table_options())).await;
    // A function of the database's own, which the filter check lets through,
    // that writes when it's called; and how to tell that it has.
    let mut wrote = format!("SELECT count(*) FROM {}", db.q("log"));
    let function = db.t("writes");
    let (make, call, unmake) = match db.kind {
        Kind::Postgres => (
            format!(
                "CREATE FUNCTION {}() RETURNS boolean LANGUAGE sql VOLATILE AS $$ INSERT INTO {} VALUES (1); SELECT true $$",
                db.q("writes"),
                db.q("log")
            ),
            format!("{}()", db.q("writes")),
            format!("DROP FUNCTION IF EXISTS {}()", db.q("writes")),
        ),
        Kind::Mysql | Kind::Mariadb => (
            format!(
                "CREATE FUNCTION {}() RETURNS INT DETERMINISTIC MODIFIES SQL DATA BEGIN INSERT INTO {} VALUES (1); RETURN 1; END",
                db.q("writes"),
                db.q("log")
            ),
            format!("{}() = 1", db.q("writes")),
            format!("DROP FUNCTION IF EXISTS {}", db.q("writes")),
        ),
        // A macro can't change a table, but taking a sequence's next value writes too.
        Kind::Duckdb => {
            db.exec(&format!("CREATE SEQUENCE {}", db.q("log_seq"))).await;
            wrote = format!(
                "SELECT count(last_value) FROM duckdb_sequences() WHERE sequence_name = {}",
                db.text(&db.t("log_seq"))
            );
            (
                format!("CREATE MACRO {}() AS nextval('{}') > 0", db.q("writes"), db.t("log_seq")),
                format!("{}()", db.q("writes")),
                format!("DROP MACRO IF EXISTS {}", db.q("writes")),
            )
        }
        // They have no functions of their own to write with.
        Kind::Sqlite | Kind::Clickhouse => return,
    };
    db.exec(&unmake).await;
    db.exec(&make).await;
    let reader = db.session.read_only();
    for (table, order) in [("people", ""), ("unkeyed", ""), ("unkeyed", "name")] {
        let info = db.table(table).await;
        let shape = db.shape(&info).await;
        let view = RowsView { filter: call.clone(), order: order.into() };
        let page = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 10, None).await;
        let stop = Stop::new();
        let counted = browse::count_rows(&reader, &info.table, &call, &stop).await;
        let writes = db.one(&wrote).await;
        assert_eq!(writes.as_deref(), Some("0"), "{:?}: {function} wrote ({page:?}, {counted:?})", db.kind);
        assert!(page.is_err() && counted.is_err(), "{:?}: {table}: {page:?} {counted:?}", db.kind);
    }
    reader.close().await;
    db.exec(&unmake).await;
}

// ---------------------------------------------------------------- checks

async fn the_schema_mark_follows_the_schema_not_the_rows(db: &Db) {
    db.people(3).await;
    let mark =
        || async { check::schema_mark(&db.session).await.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind)) };
    let first = mark().await;
    db.exec(&format!("INSERT INTO {} VALUES (4, 'p04', 6, NULL)", db.q("people"))).await;
    assert_eq!(mark().await, first, "{:?}: rows don't move it", db.kind);
    db.exec(&format!("ALTER TABLE {} ADD COLUMN extra INTEGER", db.q("people"))).await;
    if first.is_some() {
        assert_ne!(mark().await, first, "{:?}: a new column moves it", db.kind);
    }
    let text = check::schema_text(&db.session, 100_000).await.unwrap();
    assert!(text.contains(&db.t("people")), "{:?}: the schema text names the table", db.kind);
}

async fn explain_plans_without_running_a_change(db: &Db) {
    db.people(3).await;
    for statement in [
        format!("DELETE FROM {} WHERE id = 1", db.q("people")),
        format!("UPDATE {} SET name = 'x' WHERE id = 2", db.q("people")),
        format!("SELECT * FROM {} WHERE id = 1", db.q("people")),
    ] {
        let plan = check::explain(&db.session, &statement).await;
        if db.kind == Kind::Clickhouse && !statement.starts_with("SELECT") {
            let why = plan.expect_err("it has no plan for a change").message;
            assert_eq!(why, "ClickHouse has a plan only for statements that read rows.");
            continue;
        }
        let plan = plan.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
        assert!(!plan.text.trim().is_empty(), "{:?}: {statement}", db.kind);
    }
    // A whole table's: SQLite empties it in one step, so it has no plan to show.
    if db.kind != Kind::Clickhouse {
        let all = format!("DELETE FROM {}", db.q("people"));
        check::explain(&db.session, &all).await.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    }
    let names = db.rows(&format!("SELECT name FROM {} ORDER BY id", db.q("people"))).await;
    assert_eq!(column(&names, 0), some(&["p01", "p02", "p03"]), "{:?}: nothing ran", db.kind);
    let counted =
        check::count(&db.session, &format!("SELECT count(*) FROM {}", db.q("people"))).await.unwrap();
    assert_eq!(counted, 3, "{:?}", db.kind);
}

async fn routines_and_sequences_are_listed(db: &Db) {
    let (function, sequence) = match db.kind {
        Kind::Postgres => (
            Some(format!(
                "CREATE FUNCTION {}(x integer) RETURNS integer LANGUAGE sql IMMUTABLE AS 'SELECT x * 2'",
                db.q("double")
            )),
            Some(format!("CREATE SEQUENCE {} START 1000", db.q("seq"))),
        ),
        Kind::Mysql => (
            Some(format!("CREATE FUNCTION {}(x INT) RETURNS INT DETERMINISTIC RETURN x * 2", db.q("double"))),
            None,
        ),
        Kind::Mariadb => (
            Some(format!("CREATE FUNCTION {}(x INT) RETURNS INT DETERMINISTIC RETURN x * 2", db.q("double"))),
            // Uncached: a cached sequence's next value isn't known, and says so.
            Some(format!("CREATE SEQUENCE {} START WITH 1000 NOCACHE", db.q("seq"))),
        ),
        Kind::Duckdb => (
            Some(format!("CREATE MACRO {}(x) AS x * 2", db.q("double"))),
            Some(format!("CREATE SEQUENCE {} START 1000", db.q("seq"))),
        ),
        Kind::Clickhouse => (Some(format!("CREATE FUNCTION {} AS (x) -> x * 2", db.q("double"))), None),
        Kind::Sqlite => (None, None),
    };
    let drop_them = || async {
        let drop_function = match db.kind {
            Kind::Postgres => format!("DROP FUNCTION IF EXISTS {}(integer)", db.q("double")),
            _ => format!("DROP FUNCTION IF EXISTS {}", db.q("double")),
        };
        let _ = db.try_exec(&drop_function).await;
        let _ = db.try_exec(&format!("DROP SEQUENCE IF EXISTS {}", db.q("seq"))).await;
    };
    if db.kind != Kind::Sqlite {
        drop_them().await;
    }
    for sql in function.iter().chain(sequence.iter()) {
        db.exec(sql).await;
    }
    let listed = routines::list(&db.session).await.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    let own: Vec<_> = listed.iter().filter(|o| o.name.starts_with(&db.prefix)).collect();
    if function.is_some() {
        let found =
            own.iter().find(|o| o.name == db.t("double")).unwrap_or_else(|| panic!("{:?}: {own:?}", db.kind));
        assert_eq!(found.kind, routines::Kind::Function, "{:?}", db.kind);
        let routine =
            routines::routine(&db.session, found).await.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
        let definition = routine.definition.unwrap_or_default();
        assert!(definition.contains('2'), "{:?}: {definition}", db.kind);
    }
    if sequence.is_some() {
        let found =
            own.iter().find(|o| o.name == db.t("seq")).unwrap_or_else(|| panic!("{:?}: {own:?}", db.kind));
        let seq =
            routines::sequence(&db.session, found).await.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
        assert_eq!(seq.next, Some(1000), "{:?}", db.kind);
    }
    if function.is_none() && sequence.is_none() {
        assert!(own.is_empty(), "{:?}: {own:?}", db.kind);
    }
    if db.kind != Kind::Sqlite {
        drop_them().await;
    }
}

async fn export_reads_a_table_whole_and_in_order(db: &Db) {
    let info = db.people(25).await;
    let shape = db.shape(&info).await;
    let reader = db.session.read_only();
    let stop = Stop::new();
    let mut rows: Texts = Vec::new();
    let table = export::Rows::Table {
        table: info.table.clone(),
        shape: shape.clone(),
        view: RowsView::default(),
        offset: 0,
        limit: None,
    };
    let n = export::read(&reader, &table, &stop, |row| {
        rows.push(exported(row));
        Ok(())
    })
    .await
    .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    assert_eq!(n, 25, "{:?}", db.kind);
    let ids: Vec<Option<String>> = (1..=25).map(|i| Some(i.to_string())).collect();
    assert_eq!(column(&rows, 0), ids, "{:?}: in key order", db.kind);

    let mut names: Texts = Vec::new();
    let query = export::Rows::Query {
        sql: format!("SELECT name FROM {} WHERE id > 20 ORDER BY id DESC", db.q("people")),
    };
    let n = export::read(&reader, &query, &stop, |row| {
        names.push(exported(row));
        Ok(())
    })
    .await
    .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    assert_eq!(n, 5, "{:?}", db.kind);
    assert_eq!(column(&names, 0), some(&["p25", "p24", "p23", "p22", "p21"]), "{:?}", db.kind);

    // A query that changes something isn't exported from the read-only side.
    let change = export::Rows::Query { sql: format!("DELETE FROM {}", db.q("people")) };
    let refused = export::read(&reader, &change, &stop, |_| Ok(())).await;
    assert!(refused.is_err(), "{:?}", db.kind);
    assert_eq!(db.count("people").await, 25, "{:?}", db.kind);
    reader.close().await;
}

// ---------------------------------------------------------------- a connection lost
//
// Every database reached over a network answers these (ISSUES-OTHERS.md, 1). A file has no
// connection to lose: there's nobody else to have done it and not said so.

/// Another session, whose connections go through a proxy that can lose them; none for a file.
async fn far(db: &Db) -> Option<(common::Proxy, db::Session)> {
    db.on.server_var()?;
    let (proxy, config) = common::behind_a_proxy(db.config.clone());
    let opened = db::open(&config, db.password.clone()).await;
    Some((proxy, opened.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind)).0))
}

/// Up to COMMIT, nothing was saved and it says so. From COMMIT on, the server may have saved it
/// or not, and nobody here can tell which, so it says that (until 26 Dec 2026 it said nothing
/// was committed when all of it had been).
async fn a_commit_the_connection_drops_out_of_is_in_doubt(db: &Db) {
    use common::Lose;
    use ottosql::db::write::Statement;
    let Some((proxy, session)) = far(db).await else { return };
    let (kind, table) = (db.kind, db.q("made"));
    db.exec(&format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY)")).await;
    let add = |id: i32| {
        let sql = format!("INSERT INTO {table} (id) VALUES ({id})");
        Statement::alone(sql.clone(), vec![], format!("{sql};"))
    };
    let ids = async || column(&db.rows(&format!("SELECT id FROM {table} ORDER BY id")).await, 0);

    // The server did it, and its answer never came. ClickHouse has no COMMIT: each statement is one.
    let end = if kind == Kind::Clickhouse { "INSERT INTO" } else { "COMMIT" };
    proxy.lose(end, Lose::Answer);
    let failed = write::commit(&session, &[add(1)], &[]).await.unwrap_err();
    assert!(!proxy.still_to_lose(), "{kind:?}");
    assert_eq!(ids().await, some(&["1"]), "{kind:?}: saved all the same");
    assert!(failed.in_doubt && failed.failure.broken, "{kind:?}: {failed:?}");
    assert_eq!(failed.failure.message, write::IN_DOUBT, "{kind:?}");
    let hint = failed.failure.hint.unwrap();
    assert!(hint.contains("still staged") && !hint.contains("Nothing was committed"), "{kind:?}: {hint}");

    // It never reached the server. From here that looks the same.
    proxy.lose(end, Lose::Statement);
    let failed = write::commit(&session, &[add(2)], &[]).await.unwrap_err();
    assert_eq!(ids().await, some(&["1"]), "{kind:?}: not saved");
    assert!(failed.in_doubt, "{kind:?}: {failed:?}");

    // Before COMMIT there's no doubt, whether the server had done the change or not.
    let before = if kind == Kind::Clickhouse { &[][..] } else { &[Lose::Answer, Lose::Statement] };
    for &when in before {
        proxy.lose("INSERT INTO", when);
        let failed = write::commit(&session, &[add(3)], &[]).await.unwrap_err();
        assert!(!proxy.still_to_lose(), "{kind:?}");
        assert!(!failed.in_doubt && failed.failure.broken, "{kind:?} {when:?}: {failed:?}");
        assert_eq!(failed.failure.message, db::UNREACHED, "{kind:?}");
        let hint = failed.failure.hint.unwrap();
        assert!(hint.contains("Nothing was committed"), "{kind:?} {when:?}: {hint}");
        assert_eq!(ids().await, some(&["1"]), "{kind:?} {when:?}");
    }

    // The window goes on: the next Commit takes a new connection.
    write::commit(&session, &[add(4)], &[]).await.unwrap_or_else(|f| panic!("{kind:?}: {f:?}"));
    assert_eq!(ids().await, some(&["1", "4"]), "{kind:?}");
    session.close().await;
}

/// A connection that's cut with some of the rows on their way: none are in the table, and that's
/// what it says, rather than that they may be.
async fn an_import_cut_off_halfway_leaves_nothing(db: &Db) {
    use ottosql::db::import::{Conflict, Left, Load};
    let Some((proxy, session)) = far(db).await else { return };
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, note TEXT)", db.q("made"))).await;
    let column = |name: &str, type_name: &str| import::Column { type_name: type_name.into(), ..name.into() };
    // 20 MB, cut after 5.
    let long = "x".repeat(2000);
    let load = Load {
        table: browse::TableRef { schema: None, name: db.t("made"), is_view: false },
        create: None,
        columns: vec![column("id", "Int32"), column("note", "Nullable(String)")],
        key: vec![],
        conflict: Conflict::Stop,
        rows: (0..10_000).map(|n| (n + 2, vec![Some(n.to_string()), Some(long.clone())])).collect(),
    };
    proxy.cut_after(5_000_000);
    let refused = import::write(&session, &load, &AtomicBool::new(false), |_| {}).await.unwrap_err();
    assert!(!proxy.still_to_cut(), "{:?}: {refused:?}", db.kind);
    assert_eq!((refused.left, refused.stopped), (Left::Nothing, false), "{:?}: {refused:?}", db.kind);
    assert_eq!(db.count("made").await, 0, "{:?}: {refused:?}", db.kind);
    session.close().await;
}

/// The connection dropped at each step of an import: what's said to be left in the database is
/// what's there, and where nobody here can tell, that's said. Until 26 Dec 2026 it was always
/// "Nothing was imported", with the rows in when only the COMMIT's answer was lost.
async fn an_import_the_connection_drops_out_of_says_what_may_be_left(db: &Db) {
    use common::Lose;
    use ottosql::db::import::{Conflict, Left, Load};
    let Some((proxy, session)) = far(db).await else { return };
    let (kind, table) = (db.kind, db.q("made"));
    let go = AtomicBool::new(false);
    // ClickHouse takes the same key twice, so there it's a CHECK that refuses a row.
    let (check, twice) = match kind {
        Kind::Clickhouse => (", CONSTRAINT small CHECK id < 5", ["1", "9"]),
        _ => ("", ["1", "1"]),
    };
    let new = format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY{check})");
    let load = |create: bool, ids: &[&str]| Load {
        table: browse::TableRef { schema: None, name: db.t("made"), is_view: false },
        create: create.then(|| new.clone()),
        columns: vec![import::Column { type_name: "Int32".into(), ..import::Column::from("id") }],
        key: vec![],
        conflict: Conflict::Stop,
        rows: (2..).zip(ids).map(|(n, id)| (n, vec![Some(id.to_string())])).collect(),
    };
    // How many rows the table has, or nothing when it isn't there.
    let rows = async || match db.own_tables().await.is_empty() {
        true => None,
        false => Some(db.count("made").await),
    };

    // ClickHouse has one INSERT and no COMMIT, so once that's sent it may have been done.
    let commits = kind != Kind::Clickhouse;
    let there = [
        ("COMMIT", Lose::Answer, Left::MaybeRows, 2),
        ("COMMIT", Lose::Statement, Left::MaybeRows, 0),
        ("INSERT INTO", Lose::Answer, Left::Nothing, 0),
        ("INSERT INTO", Lose::Statement, Left::Nothing, 0),
    ];
    let one = [
        ("INSERT INTO", Lose::Answer, Left::MaybeRows, 2),
        ("INSERT INTO", Lose::Statement, Left::MaybeRows, 0),
    ];

    // Into a table that's there.
    for (words, when, left, there) in if commits { there.to_vec() } else { one.to_vec() } {
        unmake(db, false).await;
        db.exec(&new).await;
        proxy.lose(words, when);
        let refused = import::write(&session, &load(false, &["1", "2"]), &go, |_| {}).await.unwrap_err();
        assert!(!proxy.still_to_lose(), "{kind:?}");
        assert_eq!(
            (refused.left, rows().await),
            (left, Some(there)),
            "{kind:?} {words} {when:?}: {refused:?}"
        );
        assert!(refused.row.is_none() && !refused.stopped, "{kind:?} {words} {when:?}: {refused:?}");
    }

    // Into a new one, which some commit as they make it.
    let alone = match kind {
        Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => true,
        Kind::Postgres | Kind::Sqlite | Kind::Duckdb => false,
    };
    let made = |left, there| if alone { (left, there) } else { (Left::Nothing, None) };
    let insert = made(Left::Table, Some(0));
    let create = [
        ("CREATE TABLE", Lose::Answer, made(Left::MaybeTable, Some(0))),
        ("CREATE TABLE", Lose::Statement, made(Left::MaybeTable, None)),
    ];
    let rows_of = |(words, when, left, there)| (words, when, (left, Some(there)));
    let new_there = [
        ("COMMIT", Lose::Answer, (Left::MaybeRows, Some(2))),
        ("COMMIT", Lose::Statement, (Left::MaybeRows, alone.then_some(0))),
        ("INSERT INTO", Lose::Answer, insert),
    ];
    let filling = if commits { new_there.to_vec() } else { one.map(rows_of).to_vec() };
    for (words, when, (left, there)) in filling.into_iter().chain(create) {
        unmake(db, false).await;
        proxy.lose(words, when);
        let refused = import::write(&session, &load(true, &["1", "2"]), &go, |_| {}).await.unwrap_err();
        assert!(!proxy.still_to_lose(), "{kind:?}");
        assert_eq!(
            (refused.left, rows().await),
            (left, there),
            "{kind:?}, new, {words} {when:?}: {refused:?}"
        );
    }

    // Refused by a server that answers: a row, and a table that's there already.
    unmake(db, false).await;
    let refused = import::write(&session, &load(true, &twice), &go, |_| {}).await.unwrap_err();
    assert_eq!(
        (refused.row, refused.left, rows().await),
        (Some(3), insert.0, insert.1),
        "{kind:?}: {refused:?}"
    );
    unmake(db, false).await;
    db.exec(&new).await;
    let refused = import::write(&session, &load(true, &["1"]), &go, |_| {}).await.unwrap_err();
    assert_eq!((refused.left, rows().await), (Left::Nothing, Some(0)), "{kind:?}: {refused:?}");

    // The next import goes over a new connection.
    let done = import::write(&session, &load(false, &["1", "2"]), &go, |_| {}).await;
    assert_eq!((done, rows().await), (Ok(2), Some(2)), "{kind:?}");
    session.close().await;
}

// ---------------------------------------------------------------- types

/// One value of each type a database has, and how a page and a query tab show
/// it, as they did on 23 Dec 2026: the shape of the code may change, these may
/// not without meaning to. Where the two differ, that's today's behaviour too.
struct Case {
    type_name: &'static str,
    literal: &'static str,
    page: &'static str,
    query: &'static str,
}

/// A value both show the same way.
const fn same(type_name: &'static str, literal: &'static str, shown: &'static str) -> Case {
    Case { type_name, literal, page: shown, query: shown }
}

/// A value a page and a query tab show differently.
const fn differs(
    type_name: &'static str,
    literal: &'static str,
    page: &'static str,
    query: &'static str,
) -> Case {
    Case { type_name, literal, page, query }
}

fn cases(db: &Db) -> Vec<Case> {
    let kind = db.kind;
    match kind {
        Kind::Postgres => vec![
            same("smallint", "7", "7"),
            same("integer", "42", "42"),
            same("bigint", "9223372036854775807", "9223372036854775807"),
            same("numeric(10,2)", "12.5", "12.50"),
            same("numeric", "1.23456789012345678901", "1.23456789012345678901"),
            same("real", "1.5", "1.5"),
            same("double precision", "0.1", "0.1"),
            differs("boolean", "true", "true", "t"),
            same("text", "'text'", "text"),
            same("varchar(10)", "'var'", "var"),
            differs("char(5)", "'ab'", "ab", "ab   "),
            same("date", "'2026-12-23'", "2026-12-23"),
            same("time", "'13:45:30.25'", "13:45:30.25"),
            same("timestamp", "'2026-12-23 13:45:30.123'", "2026-12-23 13:45:30.123"),
            same("timestamptz", "'2026-12-23 13:45:30+00'", "2026-12-23 13:45:30+00"),
            same("interval", "'1 day 02:03:04'", "1 day 02:03:04"),
            same("uuid", "'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'", "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
            same("json", "'{\"b\": 2, \"a\": 1}'", "{\"b\": 2, \"a\": 1}"),
            same("jsonb", "'{\"b\": 2, \"a\": 1}'", "{\"a\": 1, \"b\": 2}"),
            same("bytea", "'\\xdeadbeef'", "\\xdeadbeef"),
            same("text[]", "ARRAY['a', 'b c']", "{a,\"b c\"}"),
            same("integer[]", "ARRAY[1, 2]", "{1,2}"),
            differs("inet", "'192.168.0.1'", "192.168.0.1/32", "192.168.0.1"),
            same("point", "'(1,2)'", "(1,2)"),
            same("xml", "'<a>1</a>'", "<a>1</a>"),
        ],
        Kind::Mysql | Kind::Mariadb => {
            // MySQL keeps JSON in a form of its own, its keys in order; MariaDB as written.
            let json = if kind == Kind::Mysql { "{\"a\": 1, \"b\": 2}" } else { "{\"b\": 2, \"a\": 1}" };
            let mut all = vec![
                same("TINYINT", "7", "7"),
                same("INT", "42", "42"),
                same("BIGINT", "9223372036854775807", "9223372036854775807"),
                same("BIGINT UNSIGNED", "18446744073709551615", "18446744073709551615"),
                same("DECIMAL(10,2)", "12.5", "12.50"),
                same("FLOAT", "1.5", "1.5"),
                same("DOUBLE", "0.1", "0.1"),
                same("BOOLEAN", "TRUE", "1"),
                differs("BIT(8)", "b'101'", "0x5", "0x05"),
                same("CHAR(5)", "'ab'", "ab"),
                same("VARCHAR(10)", "'var'", "var"),
                same("TEXT", "'text'", "text"),
                same("DATE", "'2026-12-23'", "2026-12-23"),
                same("TIME", "'13:45:30'", "13:45:30"),
                same("TIME(2)", "'13:45:30.25'", "13:45:30.25"),
                same("DATETIME(3)", "'2026-12-23 13:45:30.123'", "2026-12-23 13:45:30.123"),
                same("TIMESTAMP", "'2026-12-23 13:45:30'", "2026-12-23 13:45:30"),
                same("YEAR", "2026", "2026"),
                same("JSON", "'{\"b\": 2, \"a\": 1}'", json),
                same("BLOB", "x'DEADBEEF'", "0xDEADBEEF"),
                same("BINARY(4)", "x'DEADBEEF'", "0xDEADBEEF"),
                same("VARBINARY(10)", "x'DEADBEEF'", "0xDEADBEEF"),
                same("ENUM('a','b')", "'b'", "b"),
                same("SET('a','b')", "'a,b'", "a,b"),
            ];
            if kind == Kind::Mariadb && !db.mariadb_before([10, 7]) {
                all.push(same(
                    "UUID",
                    "'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'",
                    "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11",
                ));
            }
            if kind == Kind::Mariadb && !db.mariadb_before([10, 5]) {
                all.push(same("INET6", "'::1'", "::1"));
            }
            all
        }
        Kind::Duckdb => vec![
            same("TINYINT", "7", "7"),
            same("INTEGER", "42", "42"),
            same("BIGINT", "9223372036854775807", "9223372036854775807"),
            same("UBIGINT", "18446744073709551615", "18446744073709551615"),
            same(
                "HUGEINT",
                "170141183460469231731687303715884105727",
                "170141183460469231731687303715884105727",
            ),
            same("DECIMAL(10,2)", "12.5", "12.50"),
            same("DECIMAL(38,20)", "1.23456789012345678901", "1.23456789012345678901"),
            same("FLOAT", "1.5", "1.5"),
            same("DOUBLE", "0.1", "0.1"),
            same("BOOLEAN", "true", "true"),
            same("VARCHAR", "'text'", "text"),
            same("DATE", "'2026-12-23'", "2026-12-23"),
            same("TIME", "'13:45:30.25'", "13:45:30.25"),
            same("TIMESTAMP", "'2026-12-23 13:45:30.123'", "2026-12-23 13:45:30.123"),
            same("TIMESTAMP_S", "'2026-12-23 13:45:30'", "2026-12-23 13:45:30"),
            same("TIMESTAMP_NS", "'2026-12-23 13:45:30.123456789'", "2026-12-23 13:45:30.123456789"),
            same("INTERVAL", "'1 day 02:03:04'", "1 day 02:03:04"),
            same("UUID", "'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'", "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
            same("JSON", "'{\"b\": 2, \"a\": 1}'", "{\"b\": 2, \"a\": 1}"),
            same("BLOB", "'\\xDE\\xADok'::BLOB", "\\xDE\\xADok"),
            same("BIT", "'101'", "101"),
            same("ENUM('a', 'b')", "'b'", "b"),
            same("VARCHAR[]", "['a', 'b c', NULL]", "[a, b c, NULL]"),
            same("INTEGER[3]", "[1, 2, 3]", "[1, 2, 3]"),
            same("STRUCT(a INTEGER, b VARCHAR)", "{'a': 1, 'b': 'it''s'}", "{'a': 1, 'b': 'it\\'s'}"),
            same("MAP(VARCHAR, INTEGER)", "MAP {'k': 1}", "{k=1}"),
            same("UNION(n INTEGER, s VARCHAR)", "'x'", "x"),
        ],
        Kind::Clickhouse => vec![
            same("Int8", "-7", "-7"),
            same("Int32", "42", "42"),
            same("UInt64", "18446744073709551615", "18446744073709551615"),
            same(
                "Int128",
                "'170141183460469231731687303715884105727'",
                "170141183460469231731687303715884105727",
            ),
            same("Decimal(10, 2)", "12.5", "12.5"),
            same("Decimal(38, 20)", "'1.23456789012345678901'", "1.23456789012345678901"),
            same("Float32", "1.5", "1.5"),
            same("Float64", "0.1", "0.1"),
            same("Bool", "true", "true"),
            same("String", "'text'", "text"),
            same("FixedString(3)", "'abc'", "abc"),
            same("LowCardinality(String)", "'low'", "low"),
            same("Date", "'2026-12-23'", "2026-12-23"),
            same("Date32", "'1926-12-23'", "1926-12-23"),
            same("DateTime('UTC')", "'2026-12-23 13:45:30'", "2026-12-23 13:45:30"),
            same("DateTime64(3, 'UTC')", "'2026-12-23 13:45:30.123'", "2026-12-23 13:45:30.123"),
            same("UUID", "'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'", "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"),
            same("IPv4", "'192.168.0.1'", "192.168.0.1"),
            same("IPv6", "'::1'", "::1"),
            same("Enum8('a' = 1, 'b' = 2)", "'b'", "b"),
            same("Array(String)", "['a', 'b c']", "['a','b c']"),
            same("Map(String, Int32)", "map('k', 1)", "{'k':1}"),
            same("Tuple(a Int32, b String)", "(1, 'it''s')", "(1,'it\\'s')"),
            same("JSON", "'{\"b\": 2, \"a\": 1}'", "{\"a\":1,\"b\":2}"),
            same("Point", "(1.5, 2)", "(1.5,2)"),
        ],
        Kind::Sqlite => vec![
            same("INTEGER", "42", "42"),
            same("INTEGER", "'not a number'", "not a number"),
            same("REAL", "1.5", "1.5"),
            same("TEXT", "'text'", "text"),
            same("BLOB", "x'DEADBEEF'", "X'DEADBEEF'"),
            same("NUMERIC", "12.50", "12.5"),
            same("BOOLEAN", "1", "1"),
            same("DATE", "'2026-12-23'", "2026-12-23"),
            same("DATETIME", "'2026-12-23 13:45:30'", "2026-12-23 13:45:30"),
            same("JSON", "'{\"b\": 2}'", "{\"b\": 2}"),
            same("VARCHAR(10)", "'var'", "var"),
        ],
    }
}

/// Makes `types`, a column `c0`… for each of the database's types with a row holding one
/// of each value and another of NULLs, and an empty table like it named `other`. A type that
/// can't hold NULL has nothing in it there, such as an empty list.
async fn types_table(db: &Db, cases: &[Case], other: &str) {
    db.as_declared().await;
    for table in ["types", other] {
        let defs: Vec<String> = cases
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{} {}", db.c(&format!("c{i}")), db.with_null(c.type_name)))
            .collect();
        db.exec(&format!(
            "CREATE TABLE {} (id INTEGER PRIMARY KEY, {}){}",
            db.q(table),
            defs.join(", "),
            db.kind.table_options()
        ))
        .await;
    }
    let values: Vec<&str> = cases.iter().map(|c| c.literal).collect();
    let nulls = vec!["NULL"; cases.len()];
    db.exec(&format!(
        "INSERT INTO {} VALUES (1, {}), (2, {})",
        db.q("types"),
        values.join(", "),
        nulls.join(", ")
    ))
    .await;
}

/// One value of each type, and of bytes and bits that are written in a way of their own.
fn cases_to_export(db: &Db) -> Vec<Case> {
    let (kind, mut cases) = (db.kind, cases(db));
    // No bytes at all, which isn't NULL.
    cases.push(match kind {
        Kind::Postgres => same("bytea", "''", "\\x"),
        Kind::Mysql | Kind::Mariadb => same("BLOB", "''", "0x"),
        Kind::Duckdb => same("BLOB", "''::BLOB", ""),
        Kind::Clickhouse => same("String", "''", ""),
        Kind::Sqlite => same("BLOB", "x''", "X''"),
    });
    if matches!(kind, Kind::Mysql | Kind::Mariadb) {
        // Written in as few digits as it takes, so often in an odd number of them.
        cases.extend([
            same("BIT(1)", "b'0'", "0x0"),
            same("BIT(1)", "b'1'", "0x1"),
            same("BIT(12)", "0xABC", "0xABC"),
            same("BIT(64)", "0xFFFFFFFFFFFFFFFF", "0xFFFFFFFFFFFFFFFF"),
        ]);
    }
    cases
}

/// A table's rows as an export writes them in a format, INSERTs into `loaded`.
async fn written(db: &Db, table: &str, format: ottosql::export::Format) -> String {
    written_rows(db, table, None, format).await
}

/// The same of a `query`'s rows, whose columns are the table's.
async fn written_rows(db: &Db, table: &str, query: Option<&str>, format: ottosql::export::Format) -> String {
    use ottosql::export::{Column, Options, Writer};
    let info = db.table(table).await;
    let shape = db.shape(&info).await;
    let columns: Vec<Column> =
        shape.columns.iter().map(|c| Column::of(&c.name, &c.type_name, c.is_binary())).collect();
    let options = Options { format, into: db.q("loaded"), ..Options::default() };
    let mut out = Writer::new(Vec::new(), options, db.d(), columns).unwrap();
    let rows = match query {
        Some(sql) => export::Rows::Query { sql: sql.to_owned() },
        None => export::Rows::Table {
            table: info.table.clone(),
            shape: shape.clone(),
            view: RowsView::default(),
            offset: 0,
            limit: None,
        },
    };
    let reader = db.session.read_only();
    export::read(&reader, &rows, &Stop::new(), |row| {
        out.row(&row).unwrap();
        Ok(())
    })
    .await
    .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    reader.close().await;
    String::from_utf8(out.finish().unwrap()).unwrap()
}

/// The SQL an export writes for a table's rows gives another table the same ones.
async fn every_type_exported_as_sql_loads_back_the_same(db: &Db) {
    let cases = cases_to_export(db);
    types_table(db, &cases, "loaded").await;
    let sql = written(db, "types", ottosql::export::Format::Sql).await;
    db.exec(sql.trim_end().trim_end_matches(';')).await;
    loaded_back(db, &cases, &sql).await;
}

/// So does its CSV, once it's imported.
async fn every_type_exported_as_csv_loads_back_the_same(db: &Db) {
    let cases = cases_to_export(db);
    types_table(db, &cases, "loaded").await;
    let csv = written(db, "types", ottosql::export::Format::Csv).await;
    let into = db.table("loaded").await;
    let load = load_of(db, &into, &csv, import::Conflict::Stop, &[]).await;
    // Nothing the database wrote itself is said not to fit.
    let reader = db.session.read_only();
    for (at, column) in load.columns.iter().enumerate() {
        let values: Vec<&str> = load.rows.iter().filter_map(|(_, row)| row[at].as_deref()).collect();
        let changed = import::changed(&reader, column, &values).await;
        let changed = changed.unwrap_or_else(|f| panic!("{:?} {}: {f:?}", db.kind, column.type_name));
        assert!(changed.is_empty(), "{:?} {}: {values:?}", db.kind, column.type_name);
    }
    reader.close().await;
    let n = import::write(&db.session, &load, &AtomicBool::new(false), |_| {})
        .await
        .unwrap_or_else(|r| panic!("{:?}: {r:?}\n{csv}", db.kind));
    assert_eq!(n, 2, "{:?}", db.kind);
    loaded_back(db, &cases, &csv).await;
}

/// A table's SQL as File → Export… writes it, with its CREATE TABLE or only its rows.
async fn sql_file(db: &Db, table: &str, create: bool) -> String {
    use ottosql::export::{Column, Format, Options};
    let info = db.table(table).await;
    let shape = db.shape(&info).await;
    let columns = Column::of_table(&shape);
    let create = create.then(String::new);
    let options = Options { format: Format::Sql, into: db.q(table), create, ..Options::default() };
    let rows = export::Rows::Table {
        table: info.table.clone(),
        shape,
        view: RowsView::default(),
        offset: 0,
        limit: None,
    };
    let reader = db.session.read_only();
    let (_, text) = export::write(&reader, &rows, columns, options, Vec::new(), &Stop::new(), |_| Ok(()))
        .await
        .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    reader.close().await;
    String::from_utf8(text).unwrap()
}

/// Runs a file's statements in turn, as loading it does; each has to work.
async fn load(db: &Db, file: &str) {
    for statement in ottosql::editor::sql::statements(file, db.d()) {
        let ran = db.try_exec(&file[statement.clone()]).await;
        ran.unwrap_or_else(|e| panic!("{:?}: {}\n{e:?}\n\n{file}", db.kind, &file[statement]));
    }
}

/// The ways a database numbers a table's rows itself: its id column, taking its numbers from
/// the sequence made by the statement before it where they come from one.
fn numbered(db: &Db) -> Vec<(Option<String>, String)> {
    let own = |id: &str| (None, id.to_owned());
    let seq = |options: &str| Some(format!("CREATE SEQUENCE {} {options}", db.q("seq")));
    match db.kind {
        Kind::Sqlite => {
            vec![own("INTEGER PRIMARY KEY"), own("INTEGER PRIMARY KEY AUTOINCREMENT")]
        }
        Kind::Postgres => vec![
            own("serial PRIMARY KEY"),
            own("bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY"),
            own("integer GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY"),
            own("integer GENERATED ALWAYS AS IDENTITY (START WITH 5 INCREMENT BY 10) PRIMARY KEY"),
            own("integer GENERATED ALWAYS AS IDENTITY (INCREMENT BY -1) PRIMARY KEY"),
            (seq("START 100"), format!("integer DEFAULT nextval('{}') PRIMARY KEY", db.t("seq"))),
        ],
        Kind::Mysql => vec![own("INT AUTO_INCREMENT PRIMARY KEY")],
        Kind::Mariadb => vec![
            own("INT AUTO_INCREMENT PRIMARY KEY"),
            // Uncached, so it goes on from the number after the last, not from the next lot's.
            (seq("START WITH 100 NOCACHE"), format!("INT DEFAULT nextval({}) PRIMARY KEY", db.q("seq"))),
        ],
        Kind::Duckdb => {
            vec![(seq("START 100"), format!("INTEGER DEFAULT nextval('{}') PRIMARY KEY", db.t("seq")))]
        }
        // Not one after another: by the clock.
        Kind::Clickhouse => vec![own("UInt64 NOT NULL DEFAULT generateSnowflakeID() PRIMARY KEY")],
    }
}

/// Makes `made`, whose id the database numbers and whose `twice` it works out, with rows
/// 1 to `n` and their notes.
async fn numbered_table(db: &Db, (sequence, id): &(Option<String>, String), n: u64) {
    db.as_declared().await;
    unmake(db, sequence.is_some()).await;
    if let Some(sequence) = sequence {
        db.exec(sequence).await;
    }
    // DuckDB only works it out as it's read.
    let twice = match db.kind {
        Kind::Duckdb => "GENERATED ALWAYS AS (qty * 2)",
        Kind::Sqlite | Kind::Postgres | Kind::Mysql | Kind::Mariadb => "GENERATED ALWAYS AS (qty * 2) STORED",
        Kind::Clickhouse => "MATERIALIZED qty * 2",
    };
    db.exec(&format!(
        "CREATE TABLE {} (id {id}, qty INTEGER, twice INTEGER {twice}, \
         note VARCHAR(100)){}",
        db.q("made"),
        db.kind.table_options()
    ))
    .await;
    for i in 1..=n {
        db.exec(&format!("INSERT INTO {} (qty, note) VALUES ({i}, 'n''{i}')", db.q("made"))).await;
    }
}

async fn unmake(db: &Db, sequence: bool) {
    db.exec(&format!("DROP TABLE IF EXISTS {}", db.q("made"))).await;
    if sequence {
        db.exec(&format!("DROP SEQUENCE IF EXISTS {}", db.q("seq"))).await;
    }
}

/// The number the database gives the next row of `made`.
async fn next_number(db: &Db) -> Option<String> {
    db.exec(&format!("INSERT INTO {} (qty) VALUES (99)", db.q("made"))).await;
    let id = db.one(&format!("SELECT id FROM {} WHERE qty = 99", db.q("made"))).await;
    if db.kind == Kind::Clickhouse {
        // By the clock, so never the same twice: only that there is one can be told.
        assert!(id.as_ref().is_some_and(|id| id != "0"), "{id:?}");
        return None;
    }
    id
}

/// A table's SQL with its CREATE TABLE makes the table again where there's none: the same
/// rows, the columns the database works out among them, and the next row's number the one it
/// would have been, though the last row was deleted.
async fn a_table_exported_as_sql_loads_back_whole(db: &Db) {
    let rows = format!("SELECT * FROM {} ORDER BY qty", db.q("made"));
    for way in numbered(db) {
        numbered_table(db, &way, 3).await;
        db.exec(&format!("DELETE FROM {} WHERE qty = 3", db.q("made"))).await;
        let was = db.rows(&rows).await;
        assert_eq!(was.len(), 2, "{:?}", db.kind);
        let file = sql_file(db, "made", true).await;
        let next = next_number(db).await;
        unmake(db, way.0.is_some()).await;

        load(db, &file).await;
        assert_eq!(db.rows(&rows).await, was, "{:?}: {way:?}\n{file}", db.kind);
        assert_eq!(next_number(db).await, next, "{:?}: {way:?}\n{file}", db.kind);
        unmake(db, way.0.is_some()).await;

        // One that never had a row starts where it would have.
        numbered_table(db, &way, 0).await;
        let file = sql_file(db, "made", true).await;
        let next = next_number(db).await;
        unmake(db, way.0.is_some()).await;
        load(db, &file).await;
        assert_eq!(next_number(db).await, next, "{:?}: {way:?}, empty\n{file}", db.kind);
        unmake(db, way.0.is_some()).await;
    }
}

/// Only the rows go into a table that's there already, whose own numbering they leave alone.
async fn rows_exported_as_sql_load_into_the_table_there(db: &Db) {
    let rows = format!("SELECT * FROM {} ORDER BY qty", db.q("made"));
    for way in numbered(db) {
        numbered_table(db, &way, 3).await;
        let was = db.rows(&rows).await;
        let file = sql_file(db, "made", false).await;
        assert!(file.starts_with("INSERT INTO "), "{:?}: {way:?}\n{file}", db.kind);
        assert_eq!(ottosql::editor::sql::statements(&file, db.d()).len(), 1, "{:?}\n{file}", db.kind);
        db.exec(&format!("DELETE FROM {} WHERE 1 = 1", db.q("made"))).await;
        load(db, &file).await;
        assert_eq!(db.rows(&rows).await, was, "{:?}: {way:?}\n{file}", db.kind);
        unmake(db, way.0.is_some()).await;
    }
}

/// MySQL and MariaDB take a 0 for a column they number as asking for the next number.
async fn a_row_numbered_0_loads_back_as_0(db: &Db) {
    let rows = format!("SELECT * FROM {} ORDER BY qty", db.q("made"));
    let numbers_itself = matches!(db.kind, Kind::Mysql | Kind::Mariadb);
    for way in numbered(db) {
        numbered_table(db, &way, 2).await;
        if numbers_itself {
            db.exec("SET sql_mode = CONCAT(@@sql_mode, ',NO_AUTO_VALUE_ON_ZERO')").await;
        }
        // PostgreSQL's ALWAYS lets no number be given but on an INSERT that says so.
        let given = if way.1.contains("ALWAYS") { "OVERRIDING SYSTEM VALUE " } else { "" };
        db.exec(&format!("INSERT INTO {} (id, qty) {given}VALUES (0, 7)", db.q("made"))).await;
        if numbers_itself {
            db.exec("SET sql_mode = DEFAULT").await;
        }
        let was = db.rows(&rows).await;
        assert_eq!(was[2][0].as_deref(), Some("0"), "{:?}: {way:?}", db.kind);
        for create in [true, false] {
            let file = sql_file(db, "made", create).await;
            if create {
                unmake(db, way.0.is_some()).await;
            } else {
                db.exec(&format!("DELETE FROM {}", db.q("made"))).await;
            }
            load(db, &file).await;
            assert_eq!(db.rows(&rows).await, was, "{:?}: {way:?}\n{file}", db.kind);
        }
        unmake(db, way.0.is_some()).await;
    }
}

/// MySQL's dates of zeros, which its default settings refuse, load back all the same, and the
/// settings are as they were after it.
async fn dates_of_zeros_load_back(db: &Db) {
    match db.kind {
        Kind::Mysql | Kind::Mariadb => {}
        // They have no such date.
        Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => return,
    }
    db.exec("SET sql_mode = 'STRICT_TRANS_TABLES'").await;
    db.exec(&format!(
        "CREATE TABLE {} (id INT PRIMARY KEY, day DATE NOT NULL DEFAULT '0000-00-00', at DATETIME)",
        db.q("made")
    ))
    .await;
    db.exec(&format!(
        "INSERT INTO {} VALUES (1, '2026-12-26', '2026-12-26 10:00:00'), (2, '0000-00-00', '0000-00-00 00:00:00'), \
         (3, '2026-00-00', '2026-12-00 00:00:00')",
        db.q("made")
    ))
    .await;
    let rows = format!("SELECT * FROM {} ORDER BY id", db.q("made"));
    let was = db.rows(&rows).await;
    for mode in ["STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE", "TRADITIONAL"] {
        for create in [true, false] {
            let file = sql_file(db, "made", create).await;
            if create {
                unmake(db, false).await;
            } else {
                db.exec(&format!("DELETE FROM {}", db.q("made"))).await;
            }
            db.exec(&format!("SET sql_mode = '{mode}'")).await;
            let before = db.one("SELECT @@sql_mode").await;
            load(db, &file).await;
            assert_eq!(db.one("SELECT @@sql_mode").await, before, "{:?}\n{file}", db.kind);
            assert_eq!(db.rows(&rows).await, was, "{:?}: {mode}\n{file}", db.kind);
        }
    }
}

/// A table's triggers run on what's added to it, not on the rows its file puts back.
async fn a_trigger_doesnt_run_over_the_rows_loaded(db: &Db) {
    let (table, trigger, log) = (db.q("made"), db.q("marks"), db.q("log"));
    db.exec(&format!("CREATE TABLE {log} (id INTEGER)")).await;
    db.exec(&format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, note VARCHAR(100))")).await;
    db.exec(&format!("INSERT INTO {table} VALUES (1, 'one'), (2, 'two')")).await;
    let row = format!("AFTER INSERT ON {table} FOR EACH ROW");
    let make = match db.kind {
        Kind::Clickhouse => unreachable!(),
        Kind::Sqlite => {
            format!("CREATE TRIGGER {trigger} {row} BEGIN INSERT INTO {log} VALUES (NEW.id); END")
        }
        Kind::Mysql | Kind::Mariadb => {
            format!("CREATE TRIGGER {trigger} {row} INSERT INTO {log} VALUES (NEW.id)")
        }
        Kind::Postgres => {
            db.exec(&format!(
                "CREATE OR REPLACE FUNCTION {trigger}() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN INSERT INTO {log} VALUES (NEW.id); RETURN NEW; END $$"
            ))
            .await;
            format!("CREATE TRIGGER {trigger} {row} EXECUTE FUNCTION {trigger}()")
        }
        Kind::Duckdb => {
            format!("CREATE TRIGGER {trigger} AFTER INSERT ON {table} INSERT INTO {log} VALUES (1)")
        }
    };
    db.exec(&make).await;
    let file = sql_file(db, "made", true).await;
    unmake(db, false).await;
    load(db, &file).await;
    assert_eq!((db.count("made").await, db.count("log").await), (2, 0), "{:?}\n{file}", db.kind);
    db.exec(&format!("INSERT INTO {table} VALUES (3, 'three')")).await;
    assert_eq!(db.count("log").await, 1, "{:?}: it's there after\n{file}", db.kind);
    if db.kind == Kind::Postgres {
        unmake(db, false).await;
        db.exec(&format!("DROP FUNCTION {trigger}()")).await;
    }
}

/// Numbers with a fraction, as a column of four bytes and one of eight take them.
const NUMBERS: [(&str, &str); 14] = [
    ("1234567.8", "0.30000000000000004"),
    ("16777216", "12345678901234567"),
    ("0.1", "0.1"),
    ("-0.000012345678", "-1234567.8901234567"),
    ("987654.3", "0.6666666666666666"),
    ("3.4028234663852886e38", "1.7976931348623157e38"),
    ("-3.4028234663852886e38", "-9007199254740993.5"),
    ("1.1754943508222875e-38", "1e-30"),
    ("1.5", "1.5"),
    ("0", "0"),
    ("100", "5"),
    ("1e15", "1e15"),
    ("33554432", "9007199254740991"),
    ("0.3", "1e22"),
];

/// A number with a fraction is in a file as it is, not as it's shown, whichever format it's in,
/// and a file loads back as the same numbers. What a page shows is as it was.
async fn numbers_are_exported_whole(db: &Db) {
    use ottosql::export::Format;
    let (four, eight) = match db.kind {
        Kind::Sqlite => ("REAL", "REAL"),
        Kind::Postgres => ("REAL", "DOUBLE PRECISION"),
        Kind::Mysql | Kind::Mariadb | Kind::Duckdb => ("FLOAT", "DOUBLE"),
        Kind::Clickhouse => ("Float32", "Float64"),
    };
    db.as_declared().await;
    for table in ["numbers", "loaded"] {
        db.exec(&format!(
            "CREATE TABLE {} (id INTEGER PRIMARY KEY, f {}, note VARCHAR(10), g {four}, d {eight}){}",
            db.q(table),
            db.with_null(four),
            db.kind.table_options()
        ))
        .await;
    }
    // Every other row has no `f`, so what's after it can't be taken for it.
    let rows: Vec<String> = NUMBERS
        .iter()
        .enumerate()
        .map(|(i, (f, d))| {
            // In quotes, as ClickHouse 26.3 doesn't read a bare one to its last digit.
            let q = if db.kind == Kind::Clickhouse { "'" } else { "" };
            let first = if i % 2 == 1 { "NULL".to_owned() } else { format!("{q}{f}{q}") };
            format!("({i}, {first}, '{i}', {q}{f}{q}, {q}{d}{q})")
        })
        .collect();
    db.exec(&format!("INSERT INTO {} VALUES {}", db.q("numbers"), rows.join(", "))).await;

    // In SQLite a REAL is always of eight bytes.
    let is = |text: &str, wanted: &str, four: bool| {
        if four && db.kind != Kind::Sqlite {
            text.parse::<f32>().unwrap() == wanted.parse::<f32>().unwrap()
        } else {
            text.parse::<f64>().unwrap() == wanted.parse::<f64>().unwrap()
        }
    };
    let query = format!("SELECT * FROM {} ORDER BY id", db.q("numbers"));
    for (format, before, between, start, end) in [
        (Format::Csv, 1, ",", "", ""),
        (Format::Json, 1, ", ", "  {", "}"),
        (Format::Markdown, 2, " | ", "| ", " |"),
    ] {
        for query in [None, Some(query.as_str())] {
            // The server rounds a query's FLOATs itself.
            let rounds = query.is_some() && matches!(db.kind, Kind::Mysql | Kind::Mariadb);
            let file = written_rows(db, "numbers", query, format).await;
            let at = format!("{:?} {format:?} {query:?}\n{file}", db.kind);
            for (i, (f, d)) in NUMBERS.iter().enumerate() {
                let line = file.lines().nth(before + i).unwrap().trim_end_matches(',');
                let line = line.strip_prefix(start).and_then(|l| l.strip_suffix(end)).expect(&at);
                // JSON's in quotes would be no number.
                let values: Vec<&str> =
                    line.split(between).map(|v| v.split_once("\": ").map_or(v, |(_, v)| v)).collect();
                assert_eq!(values.len(), 5, "{at}");
                assert_eq!(matches!(values[1], "" | "null"), i % 2 == 1, "{at}");
                if !rounds {
                    assert!(i % 2 == 1 || is(values[1], f, true), "{} for {f}: {at}", values[1]);
                    assert!(is(values[3], f, true), "{} for {f}: {at}", values[3]);
                }
                assert!(is(values[4], d, false), "{} for {d}: {at}", values[4]);
            }
        }
    }

    // Loaded back, by the database's own word for each.
    let exact = match db.kind {
        Kind::Sqlite => "printf('%!.17g', f), printf('%!.17g', g), printf('%!.17g', d)",
        Kind::Mysql | Kind::Mariadb => "f + 0e0, g + 0e0, d",
        Kind::Postgres | Kind::Duckdb => "CAST(f AS VARCHAR), CAST(g AS VARCHAR), CAST(d AS VARCHAR)",
        Kind::Clickhouse => "toString(f), toString(g), toString(d)",
    };
    let of = |table: &str| format!("SELECT id, note, {exact} FROM {} ORDER BY id", db.q(table));
    let from = db.rows(&of("numbers")).await;
    assert_eq!(from.len(), NUMBERS.len());
    let sql = written(db, "numbers", Format::Sql).await;
    db.exec(sql.trim_end().trim_end_matches(';')).await;
    assert_eq!(db.rows(&of("loaded")).await, from, "{:?}\n{sql}", db.kind);
    if db.session.can().import {
        db.exec(&format!("DELETE FROM {} WHERE id >= 0", db.q("loaded"))).await;
        let csv = written(db, "numbers", Format::Csv).await;
        let into = db.table("loaded").await;
        let load = load_of(db, &into, &csv, import::Conflict::Stop, &[]).await;
        import::write(&db.session, &load, &AtomicBool::new(false), |_| {})
            .await
            .unwrap_or_else(|r| panic!("{:?}: {r:?}\n{csv}", db.kind));
        assert_eq!(db.rows(&of("loaded")).await, from, "{:?}\n{csv}", db.kind);
    }

    // What's copied out of a page is as whole, though its cells show what they did.
    let info = db.table("numbers").await;
    let shape = db.shape(&info).await;
    let page = browse::page(&db.session, &info.table, &shape, 0, 100, None).await.unwrap();
    for (row, (f, d)) in page.iter().zip(NUMBERS) {
        for (name, wanted, four) in [("f", f, true), ("g", f, true), ("d", d, false)] {
            let col = col(&shape, name);
            let Some(shown) = row[col].as_deref() else { continue };
            let whole = match shape.stored(db.d(), row, col) {
                Some(stored) => stored.whole(shown).into_owned(),
                None => shown.to_owned(),
            };
            assert!(is(&whole, wanted, four), "{:?}: {whole} for {wanted}, shown as {shown}", db.kind);
        }
    }
    let (g, d) = (col(&shape, "g"), col(&shape, "d"));
    let shown = [&page[0][g], &page[0][d], &page[2][g]].map(|v| v.as_deref().unwrap());
    let expected = match db.kind {
        Kind::Sqlite => ["1234567.8", "0.3", "0.1"],
        Kind::Mysql | Kind::Mariadb => ["1234570", "0.30000000000000004", "0.1"],
        Kind::Postgres => ["1.2345678e+06", "0.30000000000000004", "0.1"],
        Kind::Duckdb => ["1234567.75", "0.30000000000000004", "0.1"],
        Kind::Clickhouse => ["1234567.8", "0.30000000000000004", "0.1"],
    };
    assert_eq!(shown, expected, "{:?}", db.kind);
}

/// A number's digits with no zeros at either end, and the place of its point: `12.50` and
/// `1.25e1` are the same.
fn digits_of(v: &str) -> (bool, String, i64) {
    let (minus, v) = (v.starts_with('-'), v.trim_start_matches(['-', '+']));
    let (mantissa, exponent) = v.split_once(['e', 'E']).unwrap_or((v, "0"));
    let (int, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all = format!("{int}{fraction}");
    let digits = all.trim_start_matches('0');
    let point = int.len() as i64 - (all.len() - digits.len()) as i64 + exponent.parse::<i64>().unwrap();
    (minus, digits.trim_end_matches('0').to_owned(), point)
}

/// The types worked out for a file's new table keep what's in it, to the last digit: each of
/// these was rounded, refused or cut short on some database until 2026-12-26.
async fn a_new_table_keeps_every_number_of_a_file(db: &Db) {
    let (huge, fine) = ("9".repeat(70), format!("0.{}", "1234567890".repeat(5)));
    let columns: [(&str, [&str; 3]); 11] = [
        ("past_64_bits", ["18446744073709551617", "-99999999999999999999", "5"]),
        ("past_65_digits", [&huge, "1", "-2"]),
        ("exponents", ["1e-07", "250", "-1.5E+3"]),
        ("far_ones", ["1e-40", "2.5", "3"]),
        ("many_digits", ["0.1234567890123456789", "12.5", "3"]),
        ("fifty_digits", [&fine, "12.5", "3"]),
        ("doubles", ["0.30000000000000004", "1e22", "-2.5"]),
        ("past_a_double", ["9007199254740993", "1.5", "-9223372036854775808"]),
        ("codes", ["007", "0042", "12"]),
        // Without its + until 2026-12-27 (ISSUES-OTHERS.md, 5).
        ("phones", ["+447700900123", "+14155550100", "-1"]),
        ("changes", ["+1500000", "-3", "+12"]),
    ];
    let d = db.d();
    let types: Vec<String> = columns
        .iter()
        .map(|(_, values)| ottosql::import::infer(d, values.iter().map(|v| Some(*v))).type_name)
        .collect();
    let defs: Vec<String> =
        columns.iter().zip(&types).map(|((name, _), t)| format!("{} {t}", db.c(name))).collect();
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY, {})", db.q("fresh"), defs.join(", "))).await;
    let names: Vec<&str> = columns.iter().map(|(name, _)| *name).collect();
    let mut csv = format!("id,{}\n", names.join(","));
    for row in 0..3 {
        let values: Vec<&str> = columns.iter().map(|(_, values)| values[row]).collect();
        csv.push_str(&format!("{row},{}\n", values.join(",")));
    }
    let into = db.table("fresh").await;
    let load = load_of(db, &into, &csv, import::Conflict::Stop, &[]).await;
    import::write(&db.session, &load, &AtomicBool::new(false), |_| {})
        .await
        .unwrap_or_else(|r| panic!("{:?}: {r:?}\n{types:?}", db.kind));
    for ((name, values), type_name) in columns.iter().zip(&types) {
        let c = db.c(name);
        let text = match db.kind {
            Kind::Sqlite => {
                format!("CASE typeof({c}) WHEN 'real' THEN printf('%!.17g', {c}) ELSE CAST({c} AS TEXT) END")
            }
            Kind::Mysql | Kind::Mariadb => format!("CAST({c} AS CHAR)"),
            Kind::Postgres | Kind::Duckdb => format!("CAST({c} AS VARCHAR)"),
            Kind::Clickhouse => format!("toString({c})"),
        };
        let kept = db.rows(&format!("SELECT {text} FROM {} ORDER BY id", db.q("fresh"))).await;
        for (row, wanted) in kept.iter().zip(values) {
            let found = row[0].as_deref().unwrap();
            // A number of eight bytes is the one that's nearest, in however many digits.
            let nearest = || digits_of(&format!("{:e}", found.parse::<f64>().unwrap()));
            let same = match *name {
                "codes" | "phones" => found == *wanted,
                _ => digits_of(found) == digits_of(wanted) || nearest() == digits_of(wanted),
            };
            assert!(same, "{:?} {name} {type_name}: {wanted} came back {found}", db.kind);
        }
    }
}

/// What a CSV's rows are to a table with its columns.
async fn load_of(
    db: &Db,
    into: &TableInfo,
    csv: &str,
    conflict: import::Conflict,
    key: &[&str],
) -> import::Load {
    use ottosql::export::Separator;
    use ottosql::import::{NullIs, records};
    let shape = db.shape(into).await;
    let mut rows = records(csv, Separator::Comma, NullIs::Empty, 0);
    let names: Vec<String> = rows.remove(0).into_iter().flatten().collect();
    let column = |name: &String| {
        let c = shape.columns.iter().find(|c| &c.name == name).unwrap();
        import::Column {
            name: name.clone(),
            takes: db.d().takes(&c.type_name),
            type_name: c.type_name.clone(),
        }
    };
    import::Load {
        table: into.table.clone(),
        create: None,
        columns: names.iter().map(column).collect(),
        key: key.iter().map(|k| (*k).to_owned()).collect(),
        conflict,
        rows: (2..).zip(rows).collect(),
    }
}

/// A row is found by a key of bytes, whichever way the file has them written, and is then
/// stopped at, skipped or updated by that key.
async fn bytes_in_a_file_find_the_rows_that_have_them(db: &Db) {
    use import::Conflict;
    let (bytes, bits) = match db.kind {
        Kind::Postgres => ("bytea", None),
        Kind::Mysql | Kind::Mariadb => ("BINARY(4)", Some("BIT(12)")),
        Kind::Sqlite | Kind::Duckdb => ("BLOB", None),
        Kind::Clickhouse => ("String", None),
    };
    db.exec(&format!(
        "CREATE TABLE {} (id {bytes} NOT NULL PRIMARY KEY, n INTEGER, flags {}){}",
        db.q("keyed"),
        bits.unwrap_or("INTEGER"),
        db.kind.table_options()
    ))
    .await;
    let stored = |hex: &str| match db.kind {
        Kind::Postgres => format!("'\\x{hex}'"),
        Kind::Duckdb => format!("from_hex('{hex}')"),
        _ => format!("x'{hex}'"),
    };
    db.exec(&format!(
        "INSERT INTO {} VALUES ({}, 1, 5), ({}, 2, 0)",
        db.q("keyed"),
        stored("DEADBEEF"),
        stored("00FF00FF")
    ))
    .await;
    let info = db.table("keyed").await;
    let d = db.d();
    let reader = db.session.read_only();
    let of = |takes, value: &str| d.file_bytes(takes, value).unwrap();
    let key = import::Column { takes: Takes::Bytes, ..import::Column::from("id") };
    let asked: Vec<Vec<String>> =
        ["0xdeadbeef", "0x00FF 00FF", "0x01020304"].iter().map(|v| vec![of(Takes::Bytes, v)]).collect();
    let found = import::present(&reader, &info.table, std::slice::from_ref(&key), &asked)
        .await
        .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    assert_eq!(found, asked[..2].iter().cloned().collect(), "{:?}", db.kind);
    if bits.is_some() {
        let flags = import::Column { takes: Takes::Bits, ..import::Column::from("flags") };
        // By both, in either form a file can have them.
        let asked: Vec<Vec<String>> =
            [("0xDEADBEEF", "0x005"), ("0xDEADBEEF", "1"), ("0x00FF00FF", "0"), ("0x00FF00FF", "0x5")]
                .iter()
                .map(|(id, bits)| vec![of(Takes::Bytes, id), of(Takes::Bits, bits)])
                .collect();
        let found = import::present(&reader, &info.table, &[key.clone(), flags], &asked)
            .await
            .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
        assert_eq!(found, [0, 2].map(|i: usize| asked[i].clone()).into(), "{:?}", db.kind);
    }

    // One there, and one that isn't.
    let csv = "id,n\n0xDeadBeef,10\n0x01020304,30\n";
    let numbers = async || {
        let rows = db.rows(&format!("SELECT n FROM {} ORDER BY n", db.q("keyed"))).await;
        rows.into_iter().map(|r| r[0].clone().unwrap()).collect::<Vec<_>>()
    };
    let go = AtomicBool::new(false);
    let load = async |conflict| load_of(db, &info, csv, conflict, &["id"]).await;
    let refused = import::write(&db.session, &load(Conflict::Stop).await, &go, |_| {}).await.unwrap_err();
    assert_eq!(refused.row, Some(2), "{:?}: {refused:?}", db.kind);
    assert_eq!(numbers().await, ["1", "2"], "{:?}", db.kind);
    for (conflict, after) in [(Conflict::Skip, ["1", "2", "30"]), (Conflict::Update, ["2", "10", "30"])] {
        import::write(&db.session, &load(conflict).await, &go, |_| {})
            .await
            .unwrap_or_else(|r| panic!("{:?}: {r:?}", db.kind));
        assert_eq!(numbers().await, after, "{:?}: {conflict:?}", db.kind);
    }
    reader.close().await;
}

/// That `loaded` has what `types` has, after `file` was loaded into it.
async fn loaded_back(db: &Db, cases: &[Case], file: &str) {
    // Compared inside the database, by each value's own bytes or text: a value cut or
    // rounded on its way to the screen would look the same there.
    let mut wrong = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let c = db.c(&format!("c{i}"));
        let value = match db.kind {
            Kind::Mysql | Kind::Mariadb => format!("hex({c})"),
            Kind::Sqlite => format!("CASE WHEN {c} IS NOT NULL THEN typeof({c}) || ' ' || hex({c}) END"),
            Kind::Postgres | Kind::Duckdb => format!("CAST({c} AS VARCHAR)"),
            Kind::Clickhouse => format!("toString({c})"),
        };
        let of = |table: &str| format!("SELECT {value} FROM {} ORDER BY id", db.q(table));
        let (from, back) = (db.rows(&of("types")).await, db.rows(&of("loaded")).await);
        let null = from.get(1).is_some_and(|row| row[0].is_none());
        if from != back || from.len() != 2 || from[0][0].is_none() || null != db.takes_null(case.type_name) {
            wrong.push(format!(
                "{:?} {} {}: {from:?} came back {back:?}",
                db.kind, case.type_name, case.literal
            ));
        }
    }
    assert!(wrong.is_empty(), "\n{}\n{file}", wrong.join("\n"));
}

/// A value no row has is found before the filter's run, with what there is instead.
async fn a_filter_naming_a_value_no_row_has_is_told(db: &Db) {
    let info = db.people(5).await;
    let reader = db.session.read_only();
    let warning = |filter: &'static str| values::check(&reader, &info.table, "people", filter);
    let told = warning("name = 'p99'").await.unwrap_or_else(|| panic!("{:?}: not told", db.kind));
    assert_eq!(told.text, "No row in people has name 'p99', so this matches no rows.", "{:?}", db.kind);
    for right in ["name = 'p01'", "name IN ('p01', 'p02') AND score > 1", "note IS NULL"] {
        let told = warning(right).await;
        assert!(told.is_none(), "{:?}: {right}: {}", db.kind, told.unwrap().text);
    }
    // One of two that's there is still named, and what isn't a plain filter is left alone.
    let some = warning("name IN ('p01', 'p98')").await;
    assert!(some.is_some_and(|w| w.text.contains("'p98'")), "{:?}", db.kind);
    let _ = warning("id = 1; DROP TABLE people").await;
    assert_eq!(db.count("people").await, 5, "{:?}", db.kind);
    reader.close().await;
}

/// JSON picked in the grid, or typed in the Filters panel, finds the rows that have it. MySQL
/// takes text beside its JSON for a value of another kind, so `=` found nothing and `<>` every
/// row; PostgreSQL's `json` has no `=` at all (ISSUES-OTHERS.md, section 5).
async fn a_json_value_finds_the_rows_that_have_it(db: &Db) {
    use ottosql::workspace::filters::{Condition, FilterColumn, Op, read_rows, rows_sql, value_conditions};
    // Each once, and the first again in other words where the database can tell it's the same.
    let mut documents: Vec<String> = [
        r#"{"a": 1, "b": [true, null, "x"]}"#,
        r#"{"plan": "Pro", "seats": 5}"#,
        r#"{"plan": "free", "seats": 0.1}"#,
        r#"{"said": "it's 100% \"fine\" \\ caf\u00e9 日本"}"#,
        r#"{"at": "2026-12-27 10:00:00.000000"}"#,
        "[1, 2]",
        "[2, 1]",
        "{}",
        r#""new""#,
        r#""New""#,
        r#""5""#,
        "5",
        "true",
        "null",
    ]
    .map(str::to_owned)
    .to_vec();
    let columns: &[&str] = match db.kind {
        Kind::Postgres => &["json", "jsonb"],
        Kind::Sqlite | Kind::Mysql | Kind::Mariadb | Kind::Duckdb | Kind::Clickhouse => &["JSON"],
    };
    // Its JSON is an object, and nothing else.
    if db.kind == Kind::Clickhouse {
        documents.retain(|document| document.starts_with('{'));
    }
    // What its JSON is made of from columns of its own shows as text, and MySQL knows it's not.
    match db.kind {
        Kind::Mysql => documents.extend([
            "JSON_OBJECT('made', TIMESTAMP'2026-12-27 10:00:00', 'price', CAST(19.90 AS DECIMAL(10,2)))"
                .into(),
            "JSON_OBJECT('on', DATE'2026-12-27')".into(),
            "JSON_ARRAY(TIME'10:00:00')".into(),
        ]),
        Kind::Sqlite | Kind::Postgres | Kind::Mariadb | Kind::Duckdb | Kind::Clickhouse => {}
    }
    let t = db.q("documents");
    let defs: Vec<String> =
        columns.iter().enumerate().map(|(i, type_name)| format!("d{i} {type_name}")).collect();
    db.exec(&format!(
        "CREATE TABLE {t} (id INTEGER PRIMARY KEY, {}){}",
        defs.join(", "),
        db.kind.table_options()
    ))
    .await;
    for (id, document) in documents.iter().enumerate() {
        let value = if document.starts_with("JSON_") { document.clone() } else { db.text(document) };
        let values = vec![value; columns.len()].join(", ");
        db.exec(&format!("INSERT INTO {t} VALUES ({id}, {values})")).await;
    }
    let nulls = vec!["NULL"; columns.len()].join(", ");
    db.exec(&format!("INSERT INTO {t} VALUES (100, {nulls})")).await;

    let info = db.table("documents").await;
    let shape = db.shape(&info).await;
    let reader = db.session.read_only();
    let of: Vec<FilterColumn> =
        shape.columns.iter().map(|c| FilterColumn::new(db.d(), db.session.can(), c, None)).collect();
    let found = async |filter: &str| {
        let view = RowsView { filter: filter.to_owned(), order: "id".into() };
        let rows = browse::filtered_page(&reader, &info.table, &shape, &view, 0, 100, None)
            .await
            .unwrap_or_else(|f| panic!("{:?}: {filter}: {f:?}", db.kind));
        let ids: Vec<usize> =
            column(&texts(&rows), 0).into_iter().map(|id| id.unwrap().parse().unwrap()).collect();
        ids
    };
    let page = browse::page(&db.session, &info.table, &shape, 0, 100, None).await.unwrap();
    for (at, type_name) in columns.iter().enumerate() {
        let (at, name) = (at + 1, format!("d{at}"));
        for (id, row) in page.iter().enumerate().take(documents.len()) {
            let picked = shape.copied(db.d(), row, at).unwrap();
            let conditions =
                value_conditions(db.d(), &of[at].clone().holding(picked.form), Some(&picked.text));
            let others: Vec<usize> = (0..documents.len()).filter(|other| *other != id).collect();
            assert_eq!(found(&conditions[0]).await, [id], "{:?} {type_name}: {}", db.kind, conditions[0]);
            assert_eq!(found(&conditions[1]).await, others, "{:?} {type_name}: {}", db.kind, conditions[1]);
            // The panel reads each back, and from its box writes one that finds the same.
            for (condition, finds) in conditions.iter().zip([&vec![id], &others]) {
                let (mut rows, any) = read_rows(condition, db.d(), &of)
                    .unwrap_or_else(|| panic!("{:?}: {condition} isn't read back", db.kind));
                rows[0].words = None;
                assert!(of[at].ops().contains(&rows[0].op), "{:?}: {condition}", db.kind);
                let again = rows_sql(&rows, any, db.d(), &of);
                assert_eq!(found(&again).await, *finds, "{:?} {type_name}: {again}", db.kind);
            }
            // Nor is a value that's there said to be missing.
            let told = values::check(&reader, &info.table, "documents", &conditions[0]).await;
            assert!(told.is_none(), "{:?}: {}: {}", db.kind, conditions[0], told.unwrap().text);
        }

        // Typed in a box: whatever a column of JSON offers.
        let row = |op, value: &str| Condition {
            column: name.clone(),
            op,
            value: value.into(),
            second: String::new(),
            words: None,
        };
        let sql = |op, value: &str| row(op, value).sql(db.d(), &of).unwrap();
        // Written another way, it's the same to those that know JSON from text.
        let spaced = found(&sql(Op::Equal, r#"{"b":[true,null,"x"],"a":1.0}"#)).await;
        match db.kind {
            Kind::Postgres | Kind::Mysql => assert_eq!(spaced, [0], "{:?} {type_name}", db.kind),
            Kind::Mariadb | Kind::Sqlite | Kind::Duckdb | Kind::Clickhouse => {
                assert!(spaced.is_empty(), "{:?}", db.kind);
            }
        }
        let contains = |value: &str| sql(Op::Contains, value);
        assert_eq!(found(&contains("seats")).await, [1, 2], "{:?} {type_name}", db.kind);
        // ClickHouse writes it with no spaces, however it came.
        let colon = if db.kind == Kind::Clickhouse { ":" } else { ": " };
        let plan = format!(r#""plan"{colon}"Pro""#);
        assert_eq!(found(&contains(&plan)).await, [1], "{:?} {type_name}", db.kind);
        assert_eq!(found(&contains("日本")).await, [3], "{:?} {type_name}", db.kind);
        // In any case, but for MariaDB, whose JSON is text that tells capitals apart.
        let any_case: &[usize] = if db.kind == Kind::Mariadb { &[] } else { &[1] };
        let plan = format!(r#""PLAN"{colon}"pro""#);
        assert_eq!(found(&contains(&plan)).await, any_case, "{:?} {type_name}", db.kind);
        let (mut rows, _) = read_rows(&contains("seats"), db.d(), &of).unwrap();
        assert_eq!((rows[0].op, rows[0].value.as_str()), (Op::Contains, "seats"), "{:?}", db.kind);
        rows[0].words = None;
        assert_eq!(rows_sql(&rows, false, db.d(), &of), contains("seats"), "{:?}", db.kind);
        assert!(of[at].ops().contains(&Op::Contains), "{:?}", db.kind);
        // Words that aren't JSON: MySQL has always found the text they are.
        if db.kind == Kind::Mysql {
            assert_eq!(found(&sql(Op::Equal, "new")).await, [8]);
            assert_eq!(sql(Op::Equal, "new"), "d0 = 'new'");
        }
        // Both at once.
        let both = format!("{} AND {}", contains("plan"), sql(Op::NotEqual, documents[1].as_str()));
        assert_eq!(found(&both).await, [2], "{:?} {type_name}: {both}", db.kind);
        assert_eq!(read_rows(&both, db.d(), &of).unwrap().0.len(), 2, "{:?}: {both}", db.kind);
    }
    reader.close().await;
}

/// What goes to the AI with a question names the tables, their columns and types, and
/// holds nothing that's in them.
async fn the_ai_is_told_the_schema_and_never_a_row(db: &Db) {
    let info = db.people(0).await;
    db.exec(&format!("INSERT INTO {} VALUES (1, 'Zebediah', 987.65, 'swordfish')", db.q("people"))).await;
    let text =
        check::schema_text(&db.session, 1_000_000).await.unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    // Its own lines: the table's, and those set in under it.
    let from = text.find(&info.table.name).unwrap_or_else(|| panic!("{:?}: the table isn't told", db.kind));
    let own = &text[from..];
    let own = own
        .match_indices('\n')
        .find(|(at, _)| !own[at + 1..].starts_with(' '))
        .map_or(own, |(at, _)| &own[..at]);
    for told in ["id", "name", "score", "note"] {
        assert!(own.contains(&format!("{told} ")), "{:?}: {told}: {own}", db.kind);
    }
    let plan = check::explain(&db.session, &format!("SELECT * FROM {} WHERE id = 1", db.q("people")))
        .await
        .unwrap_or_else(|f| panic!("{:?}: {f:?}", db.kind));
    for sent in [&text, &plan.text] {
        for value in ["Zebediah", "987.65", "swordfish"] {
            assert!(!sent.contains(value), "{:?}: {value} would go to the AI", db.kind);
        }
    }
}

async fn every_type_reads_as_text(db: &Db) {
    db.as_declared().await;
    let cases = cases(db);
    let columns: Vec<String> = (0..cases.len()).map(|i| format!("c{i}")).collect();
    let defs: Vec<String> =
        cases.iter().zip(&columns).map(|(c, name)| format!("{} {}", db.c(name), c.type_name)).collect();
    let ddl = format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, {}){}",
        db.q("types"),
        defs.join(", "),
        db.kind.table_options()
    );
    db.exec(&ddl).await;
    let values: Vec<&str> = cases.iter().map(|c| c.literal).collect();
    db.exec(&format!("INSERT INTO {} VALUES (1, {})", db.q("types"), values.join(", "))).await;

    let info = db.table("types").await;
    let shape = db.shape(&info).await;
    let page = texts(&browse::page(&db.session, &info.table, &shape, 0, 1, None).await.unwrap());
    let list: Vec<String> = columns.iter().map(|c| db.c(c)).collect();
    let queried = db.rows(&format!("SELECT {} FROM {}", list.join(", "), db.q("types"))).await;

    let mut wrong = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let shown = page[0][col(&shape, &columns[i])].clone();
        let ran = queried[0][i].clone();
        if shown.as_deref() != Some(case.page) || ran.as_deref() != Some(case.query) {
            wrong.push(format!(
                "{:?} {} {}: page {shown:?} (was {:?}), query {ran:?} (was {:?})",
                db.kind, case.type_name, case.literal, case.page, case.query
            ));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Its URL, as `DATABASE_URL` has it with every odd character coded, fills the
/// form in, and the form then opens the same database (CONN-20).
async fn its_own_url_pasted_opens_it(db: &Db) {
    let coded = |text: &str| -> String {
        let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'/';
        text.bytes().map(|b| if plain(b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
    };
    let (scheme, library) = match db.kind {
        Kind::Sqlite => ("sqlite", "+aiosqlite"),
        Kind::Duckdb => ("duckdb", ""),
        Kind::Postgres => ("postgresql", "+psycopg2"),
        Kind::Mysql => ("mysql", "+pymysql"),
        Kind::Mariadb => ("mariadb", "+mariadbconnector"),
        Kind::Clickhouse => ("clickhouse", "+http"),
    };
    let server = &db.config.server;
    let rest = match db.kind {
        Kind::Sqlite | Kind::Duckdb => coded(&db.config.file.path),
        Kind::Postgres | Kind::Mysql | Kind::Mariadb | Kind::Clickhouse => {
            let password = coded(db.password.as_deref().unwrap_or_default());
            let (user, database) = (coded(&server.user), coded(&server.database));
            format!("{user}:{password}@{}:{}/{database}", server.host, server.port)
        }
    };
    db.exec(&format!("CREATE TABLE {} (id INTEGER PRIMARY KEY)", db.q("here"))).await;
    for scheme in [scheme.to_owned(), format!("{scheme}{library}"), format!("jdbc:{scheme}")] {
        let url = from_url::read(&format!("DATABASE_URL=\"{scheme}://{rest}\""))
            .unwrap_or_else(|e| panic!("{scheme}: {e:?}"));
        let mut form = Draft::new();
        form.fill(&url, false);
        form.environment = form.likely_environment();
        let config = form.to_config(false).unwrap_or_else(|e| panic!("{scheme}: {e:?}"));
        assert_eq!((config.driver, config.environment), (db.kind.driver(), Environment::Local), "{scheme}");
        // Its own session holds DuckDB's file open to change it, so this one asks for the same.
        assert_eq!(config.file.path, db.config.file.path, "{scheme}");
        let config = ConnectionConfig { file: db.config.file.clone(), ..config };
        let (session, probe) =
            db::open(&config, form.password).await.unwrap_or_else(|f| panic!("{scheme}: {}", f.message));
        assert_eq!(probe.server, db.server, "{scheme}");
        let tables = browse::tables(&session).await.unwrap();
        assert!(tables.iter().any(|t| t.table.name == db.t("here")), "{scheme}: another database");
        session.close().await;
    }
}

/// Opens a table's tab with its Where bar, the cursor in it.
fn open_the_bar(app: &mut common::WorkspaceApp, table: &str) {
    use egui::Role;
    use egui_kittest::kittest::Queryable;
    only_in_the_list(app, table);
    common::wait_until(app, "the table", |a| a.query_by_role_and_label(Role::ListBoxOption, table).is_some());
    common::double_click(app, Role::ListBoxOption, table);
    common::wait_until(app, "its rows and its structure", |a| {
        let s = a.state().stats();
        a.query_by_role_and_label(Role::Grid, table).is_some() && !s.waiting && s.cache.loading == 0
    });
    common::wait_for_structure(app);
    app.get_by_role_and_label(Role::Button, "Where").click();
    app.run_ok();
}

/// Types over what's in the bar's WHERE.
fn type_in_the_bar(app: &mut common::WorkspaceApp, text: &str) {
    use egui::{Event, Key, Modifiers, Role};
    use egui_kittest::kittest::Queryable;
    app.get_by_role_and_label(Role::TextInput, "WHERE").focus();
    app.run_ok();
    app.key_press_modifiers(Modifiers::COMMAND, Key::A);
    app.key_press(Key::Backspace);
    app.run_ok();
    app.event(Event::Text(text.to_owned()));
    app.run_ok();
}

/// What's in the bar's WHERE.
fn in_the_bar(app: &common::WorkspaceApp) -> String {
    use egui::Role;
    use egui_kittest::kittest::{NodeT, Queryable};
    let bar = app.get_by_role_and_label(Role::TextInput, "WHERE");
    bar.accesskit_node().value().unwrap_or_default().to_owned()
}

/// Runs it, and says how many rows it finds.
fn rows_of_the_bar(app: &mut common::WorkspaceApp, kind: Kind) -> u64 {
    app.key_press(egui::Key::Enter);
    app.run_ok();
    let typed = in_the_bar(app);
    common::wait_until(app, &format!("{kind:?}: the rows of {typed}"), |a| {
        let drew = |what: &str| common::painted(a).iter().any(|(text, ..)| text.contains(what));
        assert!(!drew("Still showing the last results."), "{kind:?}: {typed}: {:?}", common::painted(a));
        !a.state().stats().waiting && !drew("↩ to run")
    });
    app.run_ok();
    app.state().stats().rows
}

/// The bar above a table's rows offers what the table's definition says a column can be, and the
/// database takes each as it goes in.
async fn the_where_bar_offers_what_a_column_can_be(db: &Db) {
    let columns = choosy(db).await;
    let (kind, prefix, table) = (db.kind, db.prefix.clone(), db.t("choosy"));
    let odd = db.text("it's");
    in_a_window(db, move |app| {
        open_the_bar(app, &table);
        for (column, _) in columns {
            type_in_the_bar(app, &format!("{column} = "));
            assert_eq!(suggested(app, &prefix), ["'new'", &odd, "'là-bas'"], "{kind:?}: {column}");
            app.key_press(egui::Key::ArrowDown);
            app.key_press(egui::Key::ArrowDown);
            app.key_press(egui::Key::Enter);
            app.run_ok();
            assert_eq!(in_the_bar(app), format!("{column} = {odd}"), "{kind:?}");
            assert_eq!(rows_of_the_bar(app, kind), 0, "{kind:?}: {column}");
        }
        type_in_the_bar(app, "free = ");
        assert!(suggested(app, &prefix).is_empty(), "{kind:?}: {:?}", suggested(app, &prefix));
    })
    .await;
    drop_choosy(db).await;
}

/// Where the definition says nothing of a column's values, those in the rows that were read are
/// offered, if it has few different ones. Each finds its rows.
async fn the_where_bar_offers_what_its_rows_have(db: &Db) {
    let values = ["NL", "it's", "là-bas", "a\\b", "50% \"off\"", "-- no; not this", "Ωμέγα"];
    db.exec(&format!(
        "CREATE TABLE {} (id INTEGER PRIMARY KEY, {} VARCHAR(40), title VARCHAR(40), email VARCHAR(40), total INTEGER){}",
        db.q("visits"),
        db.c("Home Country"),
        db.kind.table_options()
    ))
    .await;
    // The first is there most, and so on down.
    let mut rows = Vec::new();
    for (at, value) in values.iter().enumerate() {
        for _ in 0..values.len() + 1 - at {
            let id = rows.len() + 1;
            rows.push(format!("({id}, {}, 'title {id}', 'same@mail.dev', 5)", db.text(value)));
        }
    }
    let id = rows.len() + 1;
    rows.push(format!("({id}, NULL, 'title {id}', 'same@mail.dev', 5)"));
    db.exec(&format!("INSERT INTO {} VALUES {}", db.q("visits"), rows.join(", "))).await;
    let (kind, prefix, table, d) = (db.kind, db.prefix.clone(), db.t("visits"), db.d());
    let offered: Vec<String> = values.iter().map(|value| db.text(value)).collect();
    in_a_window(db, move |app| {
        open_the_bar(app, &table);
        type_in_the_bar(app, "coun");
        let column = d.identifier("Home Country");
        assert_eq!(suggested(app, &prefix)[0], column, "{kind:?}");
        app.key_press(egui::Key::Tab);
        app.run_ok();
        for (at, value) in offered.iter().enumerate() {
            type_in_the_bar(app, &format!("{column} = "));
            assert_eq!(suggested(app, &prefix), offered, "{kind:?}");
            for _ in 0..=at {
                app.key_press(egui::Key::ArrowDown);
            }
            app.key_press(egui::Key::Enter);
            app.run_ok();
            assert_eq!(in_the_bar(app), format!("{column} = {value}"), "{kind:?}");
            assert_eq!(rows_of_the_bar(app, kind) as usize, offered.len() + 1 - at, "{kind:?}: {value}");
        }
        for nothing in ["title = ", "email = ", "total = "] {
            type_in_the_bar(app, nothing);
            assert!(suggested(app, &prefix).is_empty(), "{kind:?}: {:?}", suggested(app, &prefix));
        }
    })
    .await;
}

/// Each word the bars above the rows offer (`ilike`, `nulls last`) is one this database knows
/// where it's offered.
async fn every_word_the_bars_offer_is_sql_here(db: &Db) {
    use ottosql::editor::SuggestionKind;
    use ottosql::editor::clause::{Clause, Known, KnownColumn, suggest};
    db.people(3).await;
    let (d, people) = (db.d(), db.q("people"));
    let column = |name: &str, type_name: &str| KnownColumn {
        name: name.into(),
        type_name: type_name.into(),
        label: type_name.into(),
    };
    let columns = vec![column("id", "integer"), column("name", "varchar(100)"), column("note", "text")];
    let known = Known::new(&db.t("people"), columns, vec![], vec![], Some(vec![]), d);
    let words = |clause, text: &str| -> Vec<String> {
        let offer = suggest(text, text.len(), clause, &known, true, d);
        let items = offer.map(|offer| offer.items).unwrap_or_default();
        items.into_iter().filter(|i| i.kind == SuggestionKind::Keyword).map(|i| i.text).collect()
    };
    let mut ran = 0;
    let mut wrong = Vec::new();
    for (clause, before) in [
        (Clause::Where, ""),
        (Clause::Where, "name "),
        (Clause::Where, "name is "),
        (Clause::Where, "(name = 'x') is "),
        (Clause::Where, "(name = 'x') is not "),
        (Clause::Where, "name not "),
        (Clause::Where, "name = 'x' "),
        (Clause::Where, "id between 1 "),
        (Clause::Where, "(name = 'x') = "),
        (Clause::Where, "coalesce("),
        (Clause::Where, "case "),
        (Clause::Where, "case when id = 1 "),
        (Clause::Where, "case when id = 1 then 2 "),
        (Clause::Where, "cast(id "),
        (Clause::OrderBy, ""),
        (Clause::OrderBy, "id "),
        (Clause::OrderBy, "id desc "),
        (Clause::OrderBy, "id desc nulls "),
    ] {
        for word in words(clause, before) {
            // What makes a whole clause of it.
            let rest = match (before, word.as_str()) {
                // These are asked of what's true or not.
                ("name is ", "true" | "false" | "not true" | "not false") | ("name ", "and" | "or") => {
                    continue;
                }
                ("case when id = 1 ", "and" | "or") => "id = 1 then 2 end = 2",
                (_, "not" | "and" | "or") if before != "id between 1 " => "id = 1",
                ("id between 1 ", "and") => "2",
                ("case ", "when") => "id = 1 then 1 end = 1",
                ("case when id = 1 ", "then") => "2 end = 2",
                ("case when id = 1 then 2 ", "when") => "id = 2 then 3 end = 2",
                ("case when id = 1 then 2 ", "else") => "3 end = 2",
                ("case when id = 1 then 2 ", "end") => "= 2",
                ("", "case") if clause == Clause::OrderBy => "when id = 1 then 0 else 1 end",
                (_, "case") => match before {
                    "" => "when id = 1 then 0 else 1 end = 0",
                    "coalesce(" => "when id = 1 then 0 else 1 end, 1) = 1",
                    _ => "when id = 1 then (1 = 1) else (1 = 2) end",
                },
                ("coalesce(", "null") => ", 1) = 1",
                ("coalesce(", "true" | "false") => ", (1 = 1)) = (1 = 1)",
                ("cast(id ", "as") => match db.kind {
                    Kind::Mysql | Kind::Mariadb => "char) = '1'",
                    Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => "varchar(9)) = '1'",
                },
                (_, "between" | "not between") => "'a' and 'b'",
                (
                    _,
                    "like" | "not like" | "ilike" | "not ilike" | "regexp" | "not regexp" | "glob"
                    | "not glob" | "similar to" | "not similar to",
                ) => "'p.*'",
                _ => "",
            };
            let word = word.replace("()", "('p01', 'p02')");
            let written = format!("{before}{word} {rest}");
            let sql = match clause {
                Clause::Where => format!("SELECT count(*) FROM {people} WHERE {written}"),
                Clause::OrderBy => format!("SELECT id FROM {people} ORDER BY {written}"),
            };
            ran += 1;
            if let Err(e) = db.try_exec(&sql).await {
                wrong.push(format!("{written}: {}", e.failure.message));
            }
        }
    }
    assert!(ran > 40, "{:?}: only {ran} were tried", db.kind);
    assert!(wrong.is_empty(), "{:?} {}:\n{}", db.kind, db.server, wrong.join("\n"));
}

/// Each is tried in a statement of its own, right after the table's name.
async fn every_word_offered_right_after_a_table_is_sql_here(db: &Db) {
    use ottosql::editor::{SchemaIndex, SuggestionKind, complete::suggest};
    db.people(3).await;
    let (d, people, friends) = (db.d(), db.q("people"), db.q("friends"));
    db.exec(&format!(
        "CREATE TABLE {friends} (id INTEGER PRIMARY KEY, name VARCHAR(100) NOT NULL, \
         score NUMERIC(10,2), note TEXT){}",
        db.kind.table_options()
    ))
    .await;
    let known = SchemaIndex::new(vec![db.t("people"), db.t("friends")]);
    let words = |before: &str| -> BTreeSet<String> {
        let typed = ('a'..='z').map(|letter| format!("{before} {letter}"));
        let offers = typed.filter_map(|text| suggest(&text, text.len(), &known, false, d).0);
        let items =
            offers.inspect(|offer| assert!(offer.unchosen, "{:?} {before}", db.kind)).flat_map(|o| o.items);
        items.filter(|i| i.kind == SuggestionKind::Keyword).map(|i| i.text).collect()
    };
    // Those a database has of its own, which want a table made for them.
    let own = [
        "any",
        "anti",
        "array",
        "asof",
        "final",
        "format",
        "global",
        "paste",
        "positional",
        "prewhere",
        "qualify",
        "sample",
        "semi",
        "settings",
        "straight_join",
        "tablesample",
    ];
    let on = format!("on {friends}.id = {people}.id");
    let joined = |word: &str, then: &str| match word {
        "join" => Some(format!("{friends} {on} {then}")),
        "left" | "inner" | "right" | "full" => Some(format!("join {friends} {on} {then}")),
        "cross" | "natural" => Some(format!("join {friends} {then}")),
        _ => None,
    };
    let select = format!("select 1 from {people}");
    let join = format!("select 1 from {people} join {friends}");
    let update = format!("update {people}");
    let delete = format!("delete from {people}");
    let insert = format!("insert into {friends} select id, name, score, note from {people}");
    let set = format!("set note = 'x' where {people}.id = 1").replace(
        "set note",
        &match db.kind {
            // Two tables have one.
            Kind::Mysql | Kind::Mariadb => format!("set {people}.note"),
            Kind::Sqlite | Kind::Postgres | Kind::Duckdb | Kind::Clickhouse => "set note".to_owned(),
        },
    );
    let (mut ran, mut wrong) = (0, Vec::new());
    for before in [&select, &join, &update, &delete, &insert] {
        for word in words(before) {
            // An INSERT's query goes on as any other does, but for these; and a join's own
            // condition comes before what goes on from it.
            let elsewhere = *before == insert && !["on", "returning"].contains(&word.as_str())
                || *before == join && !["on", "using"].contains(&word.as_str());
            if elsewhere || own.contains(&word.as_str()) {
                continue;
            }
            // What makes a whole statement of it.
            let rest = match (word.as_str(), db.kind) {
                ("on", _) if *before == join => format!("{friends}.id = {people}.id"),
                ("using", _) if *before == join => "(id)".to_owned(),
                ("set", _) => set["set ".len()..].to_owned(),
                ("using", Kind::Mysql | Kind::Mariadb) => format!("{people} join {friends} {on}"),
                ("using", _) => format!("{friends} where {friends}.id = {people}.id"),
                ("on", Kind::Mysql | Kind::Mariadb) => "duplicate key update note = 'x'".to_owned(),
                ("on", _) => "conflict do nothing".to_owned(),
                ("where", _) => "id = 1".to_owned(),
                ("order" | "group", _) => "by id".to_owned(),
                ("limit", _) => "1".to_owned(),
                ("offset", _) => "0".to_owned(),
                ("union", _) => "all select 1".to_owned(),
                ("except" | "intersect", _) => "select 1".to_owned(),
                ("having", _) => "count(*) > 0".to_owned(),
                ("window", _) => "w as (order by id)".to_owned(),
                ("for", _) => "update".to_owned(),
                ("fetch", _) => "first 1 rows only".to_owned(),
                ("use", _) => "index ()".to_owned(),
                ("returning", _) => "id".to_owned(),
                (word, _) => joined(word, if *before == update { &set } else { "" })
                    .unwrap_or_else(|| panic!("{:?}: how does it go on? {before} {word}", db.kind)),
            };
            let mut sql = format!("{before} {word} {rest}");
            if word == "having" {
                sql = sql.replacen("select 1", "select count(*)", 1);
            }
            ran += 1;
            if let Err(e) = db.try_exec(&sql).await {
                // ClickHouse has UPDATE, for tables that are made for it.
                if db.kind != Kind::Clickhouse || *before != update || e.failure.message.contains("yntax") {
                    wrong.push(format!("{sql}: {}", e.failure.message));
                }
            }
        }
        db.exec(&format!("DELETE FROM {friends} WHERE id > 0")).await;
    }
    assert!(ran >= 15, "{:?}: only {ran} were tried", db.kind);
    assert!(wrong.is_empty(), "{:?} {}:\n{}", db.kind, db.server, wrong.join("\n"));
}

/// `select * from people wh` had nothing for WHERE, as `wh` may be the table's alias: it has now,
/// Tab takes it, and Enter still leaves an alias alone.
async fn where_comes_right_after_a_table(db: &Db) {
    use egui::accesskit::Role;
    use egui::{Event, Key};
    use egui_kittest::kittest::{NodeT, Queryable};
    db.people(1).await;
    let (kind, prefix, people) = (db.kind, db.prefix.clone(), db.t("people"));
    in_a_window(db, move |app| {
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(prefix.clone()));
        common::wait_until(app, "the table", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &people).is_some()
        });
        let text = |a: &common::WorkspaceApp| a.get_by_label("SQL editor").accesskit_node().value().unwrap();
        type_in_a_new_tab(app, &format!("select * from {people} wh"));
        app.run_ok();
        assert!(offered(app).contains(&"where".to_owned()), "{kind:?}: {:?}", offered(app));
        app.key_press(Key::Tab);
        app.run_ok();
        assert_eq!(text(app), format!("select * from {people} where"), "{kind:?}");
        type_in_a_new_tab(app, &format!("select * from {people} o"));
        app.run_ok();
        assert!(offered(app).contains(&"order".to_owned()), "{kind:?}: {:?}", offered(app));
        app.key_press(Key::Enter);
        app.run_ok();
        assert_eq!(text(app), format!("select * from {people} o\n"), "{kind:?}: it's an alias");
    })
    .await;
}

/// A filter is asked of each row, so what's of many (`count`), makes many (`unnest`) or does
/// something isn't offered. The database itself says which those are.
async fn no_function_the_bars_offer_is_of_many_rows(db: &Db) {
    use ottosql::editor::clause::{Clause, Known, KnownColumn, suggest};
    db.people(1).await;
    let d = db.d();
    let id = KnownColumn { name: "id".into(), type_name: "integer".into(), label: "integer".into() };
    let known = Known::new(&db.t("people"), vec![id], vec![], vec![], Some(vec![]), d);
    let is_offered = |name: &str| {
        let typed = &name[..name.len() - 1];
        let offer = suggest(typed, typed.len(), Clause::Where, &known, false, d);
        offer
            .is_some_and(|o| o.items.iter().any(|i| i.text.trim_end_matches("()").eq_ignore_ascii_case(name)))
    };
    let all: Vec<&str> = ottosql::editor::functions(d).collect();
    let offered: Vec<&str> = all.iter().copied().filter(|name| is_offered(name)).collect();
    assert!(offered.len() > 50, "{:?}: {offered:?}", db.kind);
    let of_many = match db.kind {
        Kind::Postgres => Some(
            "SELECT DISTINCT proname::text FROM pg_proc p WHERE pronamespace = 'pg_catalog'::regnamespace \
             AND (prokind <> 'f' OR proretset) AND NOT EXISTS (SELECT 1 FROM pg_proc o \
             WHERE o.proname = p.proname AND o.prokind = 'f' AND NOT o.proretset)",
        ),
        Kind::Sqlite => Some(
            "SELECT DISTINCT name FROM pragma_function_list f WHERE type <> 's' \
             AND NOT EXISTS (SELECT 1 FROM pragma_function_list o WHERE o.name = f.name AND o.type = 's')",
        ),
        Kind::Duckdb => Some(
            "SELECT DISTINCT function_name FROM duckdb_functions() f WHERE function_type = 'aggregate' \
             AND NOT EXISTS (SELECT 1 FROM duckdb_functions() o WHERE o.function_name = f.function_name \
             AND o.function_type IN ('scalar', 'macro'))",
        ),
        Kind::Clickhouse => Some("SELECT name FROM system.functions WHERE is_aggregate = 1"),
        // Neither lists its own: they say so of one that's used where it can't be.
        Kind::Mysql | Kind::Mariadb => None,
    };
    let wrong: Vec<&str> = match of_many {
        Some(sql) => {
            let rows = db.rows(sql).await;
            let of_many: BTreeSet<String> =
                rows.into_iter().filter_map(|row| row.into_iter().next()?).collect();
            assert!(of_many.contains("count") || of_many.contains("sum"), "{:?}: {of_many:?}", db.kind);
            offered.into_iter().filter(|name| of_many.contains(*name)).collect()
        }
        None => {
            let mut wrong = Vec::new();
            let refused = |message: &str| {
                let message = message.to_lowercase();
                message.contains("group function") || message.contains("window function")
            };
            for name in offered.into_iter().chain(["count"]) {
                for given in ["", "id", "id, id"] {
                    let sql = format!("SELECT 1 FROM {} WHERE {name}({given}) IS NULL", db.q("people"));
                    if db.try_exec(&sql).await.is_err_and(|e| refused(&e.failure.message)) {
                        wrong.push(name);
                        break;
                    }
                }
            }
            // The one that is, to know it would be told apart.
            assert_eq!(wrong.pop(), Some("count"), "{:?}", db.kind);
            wrong
        }
    };
    assert!(wrong.is_empty(), "{:?} {}: {wrong:?}", db.kind, db.server);
}

/// `SELECT *` written out gives what `*` gives, column by column and in that order, whichever
/// columns the database leaves out of it and wherever it has those that a join makes one of.
async fn a_star_written_out_gives_the_same(db: &Db) {
    use ottosql::editor::{SchemaIndex, complete};
    let key = "INTEGER PRIMARY KEY";
    for (table, columns) in [
        ("a", format!("extra INTEGER, id {key}, y INTEGER")),
        ("b", format!("z INTEGER, y INTEGER, id {key}")),
        ("c", format!("w {key}, z INTEGER, {} INTEGER", db.c("Two Words"))),
    ] {
        db.exec(&format!("CREATE TABLE {} ({columns})", db.q(table))).await;
    }
    // One that's worked out from the others, or that's hidden.
    let (worked_out, in_star) = match db.kind {
        Kind::Postgres | Kind::Sqlite => ("n INTEGER GENERATED ALWAYS AS (id + 1) STORED", true),
        Kind::Duckdb => ("n INTEGER GENERATED ALWAYS AS (id + 1)", true),
        Kind::Mysql => ("n INTEGER AS (id + 1) STORED, m INTEGER DEFAULT 1 INVISIBLE", true),
        Kind::Mariadb => ("n INTEGER AS (id + 1) STORED, m INTEGER INVISIBLE DEFAULT 1", true),
        Kind::Clickhouse => {
            ("n INTEGER MATERIALIZED id + 1, m INTEGER ALIAS id + 2, o INTEGER EPHEMERAL", false)
        }
    };
    db.exec(&format!("CREATE TABLE {} (id {key}, {worked_out}, last INTEGER)", db.q("d"))).await;
    db.exec(&format!("INSERT INTO {} (extra, id, y) VALUES (1, 2, 3)", db.q("a"))).await;
    db.exec(&format!("INSERT INTO {} (z, y, id) VALUES (4, 3, 2)", db.q("b"))).await;
    db.exec(&format!("INSERT INTO {} VALUES (5, 4, 6)", db.q("c"))).await;
    db.exec(&format!("INSERT INTO {} (id, last) VALUES (7, 8)", db.q("d"))).await;
    db.exec(&format!("CREATE VIEW {} AS SELECT y AS seen, id FROM {}", db.q("v"), db.q("a"))).await;

    let [a, b, c, d, v] = ["a", "b", "c", "d", "v"].map(|name| db.t(name));
    let mut index = SchemaIndex::new([&a, &b, &c, &d, &v].map(String::clone).to_vec());
    for info in db.own_tables().await {
        let columns = browse::columns(&db.session, &info.table).await.unwrap();
        let apart = columns.iter().filter(|c| c.not_in_star).map(|c| c.name.clone());
        index.set_not_in_star(&info.table.name, apart.collect());
        let columns = columns.into_iter().map(|c| (c.name, c.type_name));
        index.set_columns(&info.table.name, columns.collect());
    }
    let mut queries = vec![
        format!("SELECT * FROM {a}"),
        format!("SELECT * FROM {d}"),
        format!("SELECT * FROM {v}"),
        format!("SELECT x.* FROM {c} x"),
        format!("SELECT {a}.* FROM {a}"),
        format!("SELECT DISTINCT * FROM {a} X WHERE X.id = 2"),
        format!("SELECT 1 AS one, X.*, {d}.* FROM {a} X, {d}"),
        format!("SELECT * FROM {a} X JOIN {b} Y ON X.id = Y.id"),
        format!("SELECT * FROM {a}, {b} WHERE {a}.id = {b}.id"),
        format!("SELECT * FROM {a} CROSS JOIN {d}"),
        format!("SELECT * FROM {a} x LEFT JOIN {b} y ON x.id = y.y"),
        format!("SELECT * FROM {a} x JOIN {b} y USING (id)"),
        // Not called `y`: ClickHouse 26.3 takes `y.*` for the column `y` that the first table has.
        format!("SELECT b2.* FROM {a} x JOIN {b} b2 USING (id)"),
        format!("SELECT * FROM {a} x JOIN {b} y USING (y, id)"),
        format!("SELECT * FROM {a} x LEFT JOIN {b} y USING (id, y)"),
        format!("SELECT * FROM {a} x RIGHT JOIN {b} y USING (id)"),
        format!("SELECT * FROM {a} x RIGHT JOIN {b} y USING (id, y)"),
        format!("SELECT * FROM {a} x JOIN {b} y USING (id) JOIN {c} z USING (z)"),
        format!("SELECT * FROM {a} x JOIN {b} y ON x.id = y.id JOIN {c} z USING (z)"),
        format!("SELECT * FROM (SELECT * FROM {a} x JOIN {b} y USING (id, y)) q"),
        format!("SELECT * FROM (SELECT id AS Uno, y Two FROM {a}) q JOIN {c} z ON z.w = 5"),
        format!("WITH q AS (SELECT * FROM {d}) SELECT * FROM q"),
        format!("WITH q AS (SELECT extra AS First, y FROM {a}), r AS (SELECT * FROM q) SELECT * FROM r"),
        format!("SELECT * FROM {a} UNION ALL SELECT z, y, id FROM {b}"),
    ];
    let natural = format!("SELECT * FROM {a} x NATURAL JOIN {b} y");
    // ClickHouse has it since 26.8.
    if db.kind != Kind::Clickhouse || db.try_exec(&natural).await.is_ok() {
        queries.push(natural);
    }
    if db.kind == Kind::Clickhouse {
        queries.push(format!("SELECT * FROM {a} x ANY LEFT JOIN {b} y USING (id)"));
    } else {
        queries.push(format!("SELECT * FROM {a} x NATURAL RIGHT JOIN {b} y"));
    }
    let given = async |sql: &str| {
        let outcome = db.try_exec(sql).await.unwrap_or_else(|e| panic!("{:?}: {sql}\n{e:?}", db.kind));
        // ClickHouse puts the table's name on one that two have.
        let bare = |name: &str| name.rsplit('.').next().unwrap().to_owned();
        let names: Vec<String> = outcome.columns.iter().map(|c| bare(c)).collect();
        let mut rows = texts(&outcome.rows);
        // Either query's rows can come first.
        if sql.contains(" UNION ALL ") {
            rows.sort();
        }
        (names, rows)
    };
    for sql in queries {
        // Each star but one inside a query of its own, which is that one's.
        let stars: Vec<usize> = sql.match_indices('*').map(|(at, _)| at + 1).collect();
        let was = given(&sql).await;
        assert!(!was.1.is_empty(), "{:?}: no rows: {sql}", db.kind);
        for at in stars {
            let (offer, _) = complete::suggest(&sql, at, &index, true, db.d());
            let offer = offer.unwrap_or_else(|| panic!("{:?}: nothing for {sql} at {at}", db.kind));
            assert_eq!(offer.items.len(), 1, "{:?}: {sql}", db.kind);
            let mut whole = sql.clone();
            whole.replace_range(offer.replace.clone(), &offer.items[0].text);
            assert_eq!(given(&whole).await, was, "{:?}: {sql}\nas {whole}", db.kind);
        }
    }
    let of_d = complete::suggest(&format!("SELECT * FROM {d}"), 8, &index, true, db.d()).0.unwrap();
    let wanted = if in_star { "id, n, last" } else { "id, last" };
    assert_eq!(of_d.items[0].text, wanted, "{:?}", db.kind);
}

/// The same in the app, with the columns read as they're asked for; and the tables that come by
/// themselves after FROM.
async fn a_star_and_a_from_are_filled_in_from_the_database(db: &Db) {
    use egui::accesskit::Role;
    use egui::{Event, Key, Modifiers};
    use egui_kittest::kittest::{NodeT, Queryable};
    let hidden = match db.kind {
        Kind::Mysql | Kind::Mariadb => "m INTEGER INVISIBLE, ",
        Kind::Clickhouse => "m INTEGER MATERIALIZED 1, ",
        Kind::Postgres | Kind::Sqlite | Kind::Duckdb => "",
    };
    let columns = format!("id INTEGER PRIMARY KEY, {hidden}{} INTEGER, last INTEGER", db.c("Two Words"));
    db.exec(&format!("CREATE TABLE {} ({columns})", db.q("stars"))).await;
    db.exec(&format!("INSERT INTO {} VALUES (1, 2, 3)", db.q("stars"))).await;
    let (kind, prefix, stars, two) = (db.kind, db.prefix.clone(), db.t("stars"), db.c("Two Words"));
    in_a_window(db, move |app| {
        app.get_by_label("Filter tables and views").focus();
        app.run_ok();
        app.event(Event::Text(prefix.clone()));
        common::wait_until(app, "the table", |a| {
            a.query_by_role_and_label(Role::ListBoxOption, &stars).is_some()
        });
        let text = |a: &common::WorkspaceApp| a.get_by_label("SQL editor").accesskit_node().value().unwrap();
        type_in_a_new_tab(app, "select * from ");
        app.run_ok();
        let tables: Vec<String> = offered(app).into_iter().collect();
        assert!(tables.len() > 1, "{kind:?}: the tables, beside the list's own: {tables:?}");
        app.key_press(Key::Enter);
        app.run_ok();
        assert_eq!(text(app), "select * from \n", "{kind:?}: none of them is chosen");
        app.event(Event::Text(stars.clone()));
        app.run_ok();
        for _ in 0..format!(" from \n{stars}").chars().count() {
            app.key_press(Key::ArrowLeft);
        }
        app.run_ok();
        app.key_press_modifiers(Modifiers::CTRL, Key::Space);
        app.run_ok();
        let all = format!("id, {two}, last");
        common::wait_until(app, &format!("{kind:?}: the columns"), |a| offered(a).contains(&all));
        app.key_press(Key::Enter);
        app.run_ok();
        assert_eq!(text(app), format!("select {all} from \n{stars}"), "{kind:?}");
    })
    .await;
}

/// A name that a SELECT gives is offered in its ORDER BY, GROUP BY and HAVING where the database
/// takes it, and only there.
async fn a_name_a_select_gives_is_offered_where_the_database_takes_it(db: &Db) {
    use ottosql::editor::{SchemaIndex, complete};
    db.people(3).await;
    let people = db.t("people");
    let mut index = SchemaIndex::new(vec![people.clone()]);
    index.set_columns(&people, vec![("id".into(), "integer".into()), ("name".into(), "text".into())]);
    let from = format!("FROM {people}");
    let kind = db.kind;
    // Where a name can't be used, the database says so; but where only few do take it, it isn't
    // offered on any.
    for (marked, takes, few) in [
        (format!("SELECT id + 1 AS zz_one {from} ORDER BY zz_o|"), true, false),
        (format!("SELECT id + 1 AS zz_one {from} ORDER BY name, zz_o| DESC"), true, false),
        (format!("SELECT id + 1 AS First {from} ORDER BY firs|"), true, false),
        (format!("SELECT id AS Zz_One {from} ORDER BY zz_o|"), true, false),
        (format!("SELECT id + 1 AS zz_one {from} ORDER BY zz_o| + 1"), kind != Kind::Postgres, false),
        (format!("SELECT id + 1 AS zz_one {from} ORDER BY 1 + zz_o|"), kind != Kind::Postgres, false),
        (format!("SELECT id + 1 AS zz_one {from} ORDER BY abs(zz_o|)"), kind != Kind::Postgres, false),
        (format!("SELECT count(*) AS zz_one {from} GROUP BY name ORDER BY zz_o|"), true, false),
        (
            format!("SELECT count(*) AS zz_one {from} GROUP BY name ORDER BY zz_o| + 1"),
            matches!(kind, Kind::Sqlite | Kind::Duckdb | Kind::Clickhouse),
            kind == Kind::Mysql,
        ),
        (
            format!("SELECT id + 1 AS zz_one {from} UNION ALL SELECT id AS zz_other {from} ORDER BY zz_o|"),
            true,
            false,
        ),
        (format!("SELECT id + 1 AS zz_one {from} GROUP BY zz_o|"), true, false),
        (format!("SELECT id + 1 AS zz_one {from} GROUP BY abs(zz_o|)"), false, true),
        (format!("SELECT count(*) AS zz_one {from} GROUP BY zz_o|"), false, false),
        (
            format!("SELECT count(*) AS zz_one {from} GROUP BY name HAVING zz_o| > 0"),
            kind != Kind::Postgres,
            false,
        ),
        (format!("SELECT id AS zz_one {from} GROUP BY id HAVING zz_o| > 0"), kind != Kind::Postgres, false),
    ] {
        let at = marked.find('|').unwrap();
        let sql = marked.replacen('|', "", 1);
        let offer = complete::suggest(&sql, at, &index, false, db.d()).0;
        let given: Vec<_> = offer
            .into_iter()
            .flat_map(|o| o.items.into_iter().map(move |item| (o.replace.clone(), item)))
            .filter(|(_, item)| item.detail == "alias")
            .collect();
        assert_eq!(given.len(), usize::from(takes), "{kind:?}: {marked}: {given:?}");
        for (replace, item) in given {
            let mut whole = sql.clone();
            whole.replace_range(replace, &item.text);
            let run = db.try_exec(&whole).await;
            assert!(run.is_ok(), "{kind:?} refuses {whole}: {run:?}");
        }
        if !takes && !few {
            let whole = marked.replacen("zz_o|", "zz_one", 1);
            assert!(db.try_exec(&whole).await.is_err(), "{kind:?} takes {whole}");
        }
    }
}
