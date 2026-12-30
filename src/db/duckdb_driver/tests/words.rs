//! The words and functions the app keeps lists of, checked against DuckDB's own, so what a
//! later version adds is noticed here.

use std::collections::BTreeSet;

use super::*;
use crate::db::check::{acts_when_called, reading_calls, reads};
use crate::db::dialect::Dialect;
use crate::editor;

const D: Dialect = Dialect::Duckdb;

fn in_memory() -> Connection {
    engine::register_pieces().unwrap();
    Connection::open_in_memory().unwrap()
}

fn names(conn: &Connection, sql: &str) -> BTreeSet<String> {
    let mut asked = conn.prepare(sql).unwrap();
    asked.query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
}

/// Each of DuckDB's words, written by the app as a name, is one: a table's, a column's,
/// an alias's, and a schema's.
#[test]
fn any_word_can_be_a_name_as_the_app_writes_it() {
    let conn = in_memory();
    let words = names(&conn, "SELECT keyword_name FROM duckdb_keywords()");
    assert!(words.len() > 400, "{}", words.len());
    for word in &words {
        let name = D.identifier(word);
        for sql in [
            // With its file, as `system` and `temp` are DuckDB's own too.
            format!("CREATE SCHEMA memory.{name}"),
            format!("CREATE TABLE memory.{name}.{name}({name} INTEGER)"),
            format!("SELECT {name}, {name}.{name} FROM memory.{name}.{name} AS {name} ORDER BY {name}"),
            format!("SELECT {name}.{name} FROM memory.{name}.{name} {name}"),
            format!("SELECT 1 AS {name}"),
            format!("DROP SCHEMA memory.{name} CASCADE"),
        ] {
            conn.execute_batch(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
}

/// A function that waits, writes, runs SQL it's given or reaches for something is refused
/// where only reading is allowed. Every one that DuckDB doesn't promise to be plain is
/// either refused, or here, looked at and found to do nothing but answer.
#[test]
fn no_function_that_acts_is_unknown() {
    const ONLY_ANSWER: &[&str] = &[
        // A row, a number or an error of its own.
        "error",
        "gen_random_uuid",
        "generate_series",
        "json_each",
        "json_tree",
        "random",
        "range",
        "repeat",
        "repeat_row",
        "stats",
        "summary",
        "test_all_types",
        "test_vector_types",
        "unnest",
        "uuid",
        "uuidv4",
        "uuidv7",
        "vector_type",
        // What this connection is, and has done.
        "currval",
        "current_connection_id",
        "current_query",
        "current_query_id",
        "current_transaction_id",
        // What DuckDB is made of, and has open. Its tables are this file's, and other files
        // can't be reached (duckdb_driver::engine).
        "duckdb_approx_database_count",
        "duckdb_available_metrics",
        "duckdb_columns",
        "duckdb_connection_count",
        "duckdb_constraints",
        "duckdb_coordinate_systems",
        "duckdb_databases",
        "duckdb_dependencies",
        "duckdb_dialects",
        "duckdb_eviction_queues",
        "duckdb_extension_repositories",
        "duckdb_extensions",
        "duckdb_external_file_cache",
        "duckdb_external_resource_types",
        "duckdb_external_resources",
        "duckdb_functions",
        "duckdb_grammar_extensions",
        "duckdb_indexes",
        "duckdb_keywords",
        "duckdb_live_query_metrics",
        "duckdb_log_contexts",
        "duckdb_logs",
        "duckdb_memory",
        "duckdb_optimizers",
        "duckdb_prepared_statements",
        "duckdb_schemas",
        "duckdb_secret_type_parameters",
        "duckdb_secret_types",
        "duckdb_sequences",
        "duckdb_settings",
        "duckdb_table_sample",
        "duckdb_tables",
        "duckdb_temporary_files",
        "duckdb_triggers",
        "duckdb_types",
        "duckdb_variables",
        "duckdb_views",
        "icu_calendar_names",
        "pg_timezone_names",
        "pragma_collations",
        "pragma_database_size",
        "pragma_metadata_info",
        "pragma_platform",
        "pragma_show",
        "pragma_storage_info",
        "pragma_table_info",
        "pragma_user_agent",
        "pragma_version",
        // Not to be called in SQL: they take what only DuckDB itself can hand them.
        "arrow_scan",
        "arrow_scan_dumb",
        "seq_scan",
        // Another operator's name too, and there's no other file to be found with it.
        "glob",
    ];
    let conn = in_memory();
    let could_act = names(
        &conn,
        "SELECT DISTINCT function_name FROM duckdb_functions() \
         WHERE function_type = 'table' OR function_type = 'scalar' AND stability = 'VOLATILE'",
    );
    let unknown: Vec<&String> =
        could_act.iter().filter(|f| !acts_when_called(f, D) && !ONLY_ANSWER.contains(&f.as_str())).collect();
    assert!(unknown.is_empty(), "look at what these do: {unknown:?}");
    let all = names(&conn, "SELECT DISTINCT function_name FROM duckdb_functions()");
    for listed in ONLY_ANSWER {
        assert!(all.contains(*listed) && !acts_when_called(listed, D), "{listed}");
    }
}

/// What the AI's own lookups may call gives the same answer each time it's asked, and
/// reaches for nothing. Of those that are DuckDB's alone, each is one of its functions.
#[test]
fn what_a_lookup_may_call_only_works_out_a_value() {
    let conn = in_memory();
    let all = names(&conn, "SELECT DISTINCT function_name FROM duckdb_functions()");
    let other = names(
        &conn,
        "SELECT DISTINCT function_name FROM duckdb_functions() \
         WHERE function_type NOT IN ('scalar', 'aggregate', 'macro') OR stability = 'VOLATILE'",
    );
    let elsewhere: Vec<&str> = reading_calls(Dialect::Sqlite).collect();
    for call in reading_calls(D) {
        assert!(!acts_when_called(call, D) && !other.contains(call), "{call}");
        assert!(all.contains(call) || call == "try_cast" || elsewhere.contains(&call), "{call} isn't one");
    }
}

/// `PRAGMA x` reads only where it tells something; the rest set or do something.
#[test]
fn a_pragma_is_let_by_only_when_it_tells() {
    let conn = in_memory();
    let pragmas =
        names(&conn, "SELECT DISTINCT function_name FROM duckdb_functions() WHERE function_type = 'pragma'");
    let let_by: Vec<&str> =
        pragmas.iter().map(String::as_str).filter(|p| reads(&format!("PRAGMA {p}"), D)).collect();
    assert_eq!(
        let_by,
        [
            "collations",
            "database_list",
            "database_size",
            "extension_versions",
            "functions",
            "metadata_info",
            "platform",
            "show",
            "show_databases",
            "show_tables",
            "show_tables_expanded",
            "storage_info",
            "table_info",
            "user_agent",
            "version"
        ]
    );
    // Setting something is never reading, whatever it's called.
    let settings = names(&conn, "SELECT name FROM duckdb_settings()");
    assert!(settings.len() > 100);
    for setting in settings {
        assert!(
            !reads(&format!("PRAGMA {setting} = 1"), D) && !reads(&format!("SET {setting} = 1"), D),
            "{setting}"
        );
    }
}

/// What's offered as a person types is there to be called.
#[test]
fn every_function_offered_is_one() {
    // Written as functions, but part of the language.
    const SYNTAX: &[(&str, &str)] = &[
        ("coalesce", "coalesce(NULL, 1)"),
        ("current_time", "current_time"),
        ("current_timestamp", "current_timestamp"),
        ("extract", "extract(year FROM DATE '2026-12-24')"),
        ("ifnull", "ifnull(NULL, 1)"),
        ("try_cast", "try_cast('x' AS INTEGER)"),
    ];
    let conn = in_memory();
    let all = names(&conn, "SELECT DISTINCT lower(function_name) FROM duckdb_functions()");
    let offered = editor::functions(D).collect::<Vec<_>>();
    for (name, called) in SYNTAX {
        assert!(offered.contains(name), "{name}");
        conn.execute_batch(&format!("SELECT {called}")).unwrap_or_else(|e| panic!("{name}: {e}"));
    }
    let missing: Vec<&str> = offered
        .into_iter()
        .filter(|f| !all.contains(*f) && !SYNTAX.iter().any(|(name, _)| name == f))
        .collect();
    assert!(missing.is_empty(), "{missing:?}");
}
