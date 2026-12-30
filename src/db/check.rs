//! What the AI panel reads from the database by itself (REQUIREMENTS.md AI-2,
//! AI-9): the schema it tells the AI about, EXPLAIN for the SQL a question is
//! about, and the row count that previews what a change would touch.
//!
//! EXPLAIN and counts run on a connection of their own, never the window's
//! console (an open transaction there would take them in), inside a read-only
//! transaction that is rolled back, under a time limit. (MySQL refuses EXPLAIN
//! of a change in a read-only transaction, so there it gets an ordinary one;
//! EXPLAIN without ANALYZE never runs what it plans.) The connection is closed
//! afterwards, so nothing set on it goes back to the pool. Only one statement
//! ever runs: SQL holding a `;` anywhere but at its end is refused, whatever
//! the tokenizer makes of it.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use super::browse::{self, Column, TableInfo, TableRef};
use super::clause;
use super::dialect::short_enums;
use super::query::Outcome;
use super::{Failure, ReadOnly, Session};
use crate::editor::sql::{self, Dialect, Kind, Token};

/// How long a check may run on the server.
const TIME_LIMIT: Duration = Duration::from_secs(15);
/// How long a lookup may, as it holds up what the AI wrote.
const LOOKUP_LIMIT: Duration = Duration::from_secs(2);
/// Plan rows kept; plans longer than this are cut.
const PLAN_ROWS: usize = 400;

/// A query plan, as the server prints it.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub text: String,
    pub elapsed: Duration,
}

/// Runs EXPLAIN on one statement, without running it.
pub async fn explain(session: &Session, statement: &str) -> Result<Plan, Failure> {
    let dialect = session.dialect();
    let statement = explainable(statement, dialect)?;
    let sql = dialect.explain(statement);
    let started = Instant::now();
    let outcome = read_only(session, &sql, PLAN_ROWS, Check::Explain).await?;
    Ok(Plan { text: plan_text(&outcome, dialect), elapsed: started.elapsed() })
}

/// Runs a read-only query of OttoSQL's own and returns its first row, as text, or says why there's
/// none: its time limit ran out, or it failed.
pub(crate) async fn first_row(session: &Session, sql: &str) -> Result<Vec<Option<String>>, Unanswered> {
    let outcome = read_only_within(session, sql, 1, Check::Count, TIME_LIMIT).await?;
    let row = outcome.rows.into_iter().next().unwrap_or_default();
    Ok(row.into_iter().map(|v| v.map(String::from)).collect())
}

/// Runs a read-only `SELECT count(*) …` and reads the number it returns.
pub async fn count(session: &Session, query: &str) -> Result<u64, Failure> {
    let query = countable(query, session.dialect())?;
    let outcome = read_only(session, query, 1, Check::Count).await?;
    let first = outcome.rows.first().and_then(|row| row.first()).cloned().flatten();
    first
        .and_then(|value| value.trim().parse::<u64>().ok())
        .ok_or_else(|| Failure::plain("The count query didn't return a number."))
}

/// Runs a query for the filter panel's Ask under the short limit, keeping its
/// first `keep` rows. It may hold what the AI wrote, so it has to pass
/// [`select_only`], and it can only run on connections that can't write.
pub(super) async fn lookup(reader: &ReadOnly, query: &str, keep: usize) -> Result<Outcome, Failure> {
    let session = reader.as_session();
    let query = select_only(query, session.dialect())?;
    read_only_within(session, query, keep, Check::Count, LOOKUP_LIMIT).await.map_err(Failure::from)
}

/// Counts the rows of `child` whose `columns` hold `values`: the rows a
/// foreign key points from, at a row about to be deleted. The query is built
/// here, from quoted names and escaped values, so it needn't pass the checks
/// [`count`] puts on SQL from elsewhere; it runs read-only all the same.
pub async fn referencing(
    session: &Session,
    child: &browse::TableRef,
    columns: &[String],
    values: &[browse::KeyPart],
) -> Result<u64, Failure> {
    let d = session.dialect();
    // Quoted even when numeric: each database reads a quoted literal as the column's type.
    let matches: Vec<String> = columns
        .iter()
        .zip(values)
        .map(|(c, v)| format!("{} = {}", d.quote(c), v.sql(|text| d.text_literal(text))))
        .collect();
    let sql = format!("SELECT count(*) FROM {} WHERE {}", d.qualified(child), matches.join(" AND "));
    let outcome = read_only(session, &sql, 1, Check::Count).await?;
    let first = outcome.rows.first().and_then(|row| row.first()).cloned().flatten();
    first
        .and_then(|value| value.trim().parse::<u64>().ok())
        .ok_or_else(|| Failure::plain("The count didn't return a number."))
}

/// PostgreSQL's estimated total cost, from the top line of a text plan:
/// `Sort  (cost=912400.10..912400.11 rows=3 width=48)` gives 912400.11.
pub fn pg_cost(plan: &str) -> Option<f64> {
    let line = plan.lines().next()?;
    let rest = &line[line.find("cost=")? + "cost=".len()..];
    let total = &rest[rest.find("..")? + 2..];
    total.split(|c: char| !(c.is_ascii_digit() || c == '.')).next()?.parse().ok()
}

/// The statement, when EXPLAIN may be put in front of it: one statement that
/// reads or changes rows (EXPLAIN shows a change's plan without making it).
fn explainable(statement: &str, dialect: Dialect) -> Result<&str, Failure> {
    let statement = single(statement)?;
    const PLANNED: &[&str] =
        &["SELECT", "WITH", "INSERT", "UPDATE", "DELETE", "MERGE", "VALUES", "TABLE", "REPLACE"];
    let planned = |first: &str| PLANNED.contains(&first) || first == "FROM" && dialect.from_first();
    if sql::reads_two_ways(statement, dialect) {
        return Err(Failure::plain("What's in its /*! … */ can be read two ways, so it isn't explained."));
    }
    if !starts_with(statement, dialect, planned) {
        return Err(Failure::plain("EXPLAIN only covers statements that read or change rows."));
    }
    let reads = |first: &str| matches!(first, "SELECT" | "WITH" | "FROM");
    if !dialect.explains_changes() && !starts_with(statement, dialect, reads) {
        return Err(Failure::plain("ClickHouse has a plan only for statements that read rows."));
    }
    no_side_effects(statement, dialect)?;
    Ok(statement)
}

/// The query, when it only reads: one SELECT (or WITH … SELECT) that names
/// nothing that writes, locks or waits.
fn countable(query: &str, dialect: Dialect) -> Result<&str, Failure> {
    let query = single(query)?;
    let refused = || Failure::plain("The count query wasn't read-only, so it wasn't run.");
    // What some servers run and others skip has no place in one.
    if !starts_with(query, dialect, |first| matches!(first, "SELECT" | "WITH"))
        || sql::is_write(query, dialect)
        || sql::has_version_comments(query, dialect)
    {
        return Err(refused());
    }
    const WRITES: &[&str] = &["INTO", "INSERT", "UPDATE", "DELETE", "MERGE", "LOCK"];
    let tokens = sql::tokens(query, dialect);
    if tokens
        .iter()
        .filter(|t| t.kind == Kind::Keyword || t.kind == Kind::Word)
        .any(|t| WRITES.iter().any(|w| w.eq_ignore_ascii_case(&query[t.range.clone()])))
    {
        return Err(refused());
    }
    no_side_effects(query, dialect)?;
    Ok(query)
}

/// Functions that act on the server, the session or the file system, or
/// just wait, even inside a SELECT.
const ACTING: &[&str] = &[
    "pg_sleep",
    "pg_sleep_for",
    "pg_sleep_until",
    "sleep",
    "benchmark",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_read_file",
    "pg_read_binary_file",
    "pg_ls_dir",
    "pg_stat_file",
    "lo_import",
    "lo_export",
    "dblink",
    "dblink_exec",
    "load_file",
    "set_config",
    "setval",
    "nextval",
    "pg_advisory_lock",
    "pg_advisory_xact_lock",
    "get_lock",
    "load_extension",
    "writefile",
    "readfile",
];

/// DuckDB's own, beyond [`ACTING`]: what waits, writes to the file or the log, runs SQL
/// handed to it as text, reads another file, or sets something up. Some are likely names
/// for a column, so only a call counts. (`glob` is one too, but there it's an operator, and
/// no other file can be reached whatever is called: duckdb_driver::engine.) A test reads
/// the names from DuckDB itself, so a later one's are noticed.
const DUCKDB_ACTING: &[&str] = &[
    "add_grammar_extension",
    "checkpoint",
    "copy_database",
    "create_external_resource",
    "deregister_external_resource",
    "destroy_external_resource",
    "disable_logging",
    "duckdb_secrets",
    "enable_logging",
    "enable_profiling",
    "disable_profiling",
    "force_checkpoint",
    "import_database",
    "json_execute_serialized_sql",
    "query",
    "query_table",
    "read_blob",
    "read_csv",
    "read_csv_auto",
    "read_duckdb",
    "read_json",
    "read_json_auto",
    "read_json_objects",
    "read_json_objects_auto",
    "read_ndjson",
    "read_ndjson_auto",
    "read_ndjson_objects",
    "read_single_csv_file",
    "read_single_json_file",
    "read_text",
    "register_external_resource",
    "register_external_resource_type",
    "remove_grammar_extension",
    "setseed",
    "sleep_ms",
    "sniff_csv",
    "truncate_duckdb_logs",
    "which_secret",
    "write_log",
];

/// ClickHouse's own, beyond [`ACTING`]. What reads elsewhere stands where a table does there, and
/// the server's word that a connection only reads doesn't stop it: `url` asks an address, with
/// whatever's put in it, and `aiGenerate` sends a column's text to somebody's AI. The rest wait,
/// go on for ever, run a program or SQL handed to them as text, or hand out what's the server's.
///
/// A test reads the names of both kinds from the server itself, so a later one's are noticed.
const CLICKHOUSE_ACTING: &[&str] = &[
    "aiClassify",
    "aiEmbed",
    "aiExtract",
    "aiFilter",
    "aiGenerate",
    "aiRedact",
    "aiSimilarity",
    "aiTranslate",
    "arrowFlight",
    "azureBlobStorage",
    "azureBlobStorageCluster",
    "bigquery",
    "catboostEvaluate",
    "cluster",
    "clusterAllReplicas",
    "cosn",
    "deltaLake",
    "deltaLakeAzure",
    "deltaLakeAzureCluster",
    "deltaLakeCluster",
    "deltaLakeLocal",
    "deltaLakeS3",
    "deltaLakeS3Cluster",
    "elasticsearch",
    "eval",
    "executable",
    "file",
    "fileCluster",
    "filesystem",
    "gcs",
    "generateSerialID",
    "getClientHTTPHeader",
    "hdfs",
    "hdfsCluster",
    "hive",
    "hudi",
    "hudiCluster",
    "iceberg",
    "icebergAzure",
    "icebergAzureCluster",
    "icebergCluster",
    "icebergHDFS",
    "icebergHDFSCluster",
    "icebergLocal",
    "icebergLocalCluster",
    "icebergS3",
    "icebergS3Cluster",
    "input",
    "jdbc",
    "logTrace",
    "loop",
    "mongodb",
    "mssql",
    "mysql",
    "odbc",
    "oracle",
    "oss",
    "paimon",
    "paimonAzure",
    "paimonAzureCluster",
    "paimonCluster",
    "paimonHDFS",
    "paimonHDFSCluster",
    "paimonLocal",
    "paimonS3",
    "paimonS3Cluster",
    "postgresql",
    "redis",
    "remote",
    "remoteSecure",
    "s3",
    "s3Cluster",
    "sleepEachRow",
    "sqlite",
    "url",
    "urlCluster",
    "viewExplain",
    "ytsaurus",
];

/// Whether calling `word` acts, by the names every database's are kept under and its own.
pub(super) fn acts_when_called(word: &str, dialect: Dialect) -> bool {
    let its_own: &[&str] = match dialect {
        Dialect::Duckdb => DUCKDB_ACTING,
        Dialect::Clickhouse => CLICKHOUSE_ACTING,
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => &[],
    };
    ACTING.iter().chain(its_own).any(|f| f.eq_ignore_ascii_case(word))
}

/// What can stand before a bracket without being a call.
const NOT_CALLS: &[&str] = &[
    "AGAINST",
    "ALL",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "BETWEEN",
    "BY",
    "CASE",
    "DISTINCT",
    "ELSE",
    "ESCAPE",
    "EXCEPT",
    "EXISTS",
    "FILTER",
    "FROM",
    "GLOB",
    "GROUP",
    "HAVING",
    "ILIKE",
    "IN",
    "INTERSECT",
    "IS",
    "JOIN",
    "LIKE",
    "LIMIT",
    "MATCH",
    "NOT",
    "OFFSET",
    "ON",
    "OR",
    "OVER",
    "REGEXP",
    "RLIKE",
    "ROW",
    "SELECT",
    "SIMILAR",
    "SOME",
    "THEN",
    "TO",
    "UNION",
    "USING",
    "VALUES",
    "WHEN",
    "WHERE",
];

/// Calls that only work out a value, on any of the databases. Anything else
/// might be a function of someone's own, which can do what it likes.
const READING_CALLS: &[&str] = &[
    "abs",
    "adddate",
    "age",
    "avg",
    "bit",
    "btrim",
    "cast",
    "ceil",
    "ceiling",
    "char",
    "char_length",
    "character",
    "character_length",
    "coalesce",
    "concat",
    "concat_ws",
    "convert",
    "count",
    "curdate",
    "current_date",
    "current_time",
    "current_timestamp",
    "curtime",
    "date",
    "date_add",
    "date_format",
    "date_part",
    "date_sub",
    "date_trunc",
    "datediff",
    "datetime",
    "day",
    "dayname",
    "dayofmonth",
    "dayofweek",
    "decimal",
    "extract",
    "floor",
    "from_unixtime",
    "greatest",
    "hour",
    "if",
    "ifnull",
    "iif",
    "initcap",
    "instr",
    "interval",
    "isnull",
    "json_contains",
    "json_extract",
    "json_unquote",
    "julianday",
    "last_day",
    "least",
    "left",
    "length",
    "localtimestamp",
    "locate",
    "lower",
    "lpad",
    "ltrim",
    "make_date",
    "make_interval",
    "max",
    "min",
    "minute",
    "mod",
    "month",
    "monthname",
    "now",
    "nullif",
    "numeric",
    "octet_length",
    "position",
    "power",
    "quarter",
    "regexp_like",
    "regexp_replace",
    "regexp_substr",
    "replace",
    "reverse",
    "right",
    "round",
    "rpad",
    "rtrim",
    "second",
    "sign",
    "split_part",
    "sqrt",
    "str_to_date",
    "strftime",
    "strpos",
    "subdate",
    "substr",
    "substring",
    "sum",
    "time",
    "timestamp",
    "timestampadd",
    "timestampdiff",
    "timestamptz",
    "to_char",
    "to_date",
    "to_timestamp",
    "translate",
    "trim",
    "trunc",
    "truncate",
    "unix_timestamp",
    "unixepoch",
    "upper",
    "varchar",
    "week",
    "weekday",
    "year",
];

/// DuckDB's own, beyond [`READING_CALLS`]: what's asked of its lists, structs, maps and
/// JSON, and its names for looking into text and dates. A test checks with DuckDB that each
/// gives the same answer every time.
const DUCKDB_READING_CALLS: &[&str] = &[
    "array_contains",
    "array_length",
    "cardinality",
    "contains",
    "date_diff",
    "datepart",
    "datesub",
    "datetrunc",
    "dayofyear",
    "ends_with",
    "epoch",
    "epoch_ms",
    "isfinite",
    "isnan",
    "isodow",
    "json_array_length",
    "json_exists",
    "json_extract_string",
    "json_type",
    "json_valid",
    "lcase",
    "len",
    "levenshtein",
    "list_contains",
    "list_extract",
    "list_has",
    "list_has_all",
    "list_has_any",
    "list_position",
    "list_value",
    "map_contains",
    "map_extract",
    "map_extract_value",
    "map_keys",
    "map_values",
    "median",
    "nfc_normalize",
    "prefix",
    "regexp_extract",
    "regexp_full_match",
    "regexp_matches",
    "starts_with",
    "strip_accents",
    "strlen",
    "strptime",
    "struct_extract",
    "suffix",
    "to_days",
    "to_hours",
    "to_minutes",
    "to_months",
    "to_weeks",
    "to_years",
    "today",
    "try_cast",
    "try_strptime",
    "ucase",
    "yearweek",
];

/// ClickHouse's own names for the like.
const CLICKHOUSE_READING_CALLS: &[&str] = &[
    "addDays",
    "addHours",
    "addMonths",
    "addWeeks",
    "addYears",
    "argMax",
    "argMin",
    "arrayDistinct",
    "arrayElement",
    "arrayStringConcat",
    "assumeNotNull",
    "countIf",
    "dateDiff",
    "dateTrunc",
    "dictGet",
    "dictHas",
    "empty",
    "endsWith",
    "extract",
    "extractAll",
    "formatDateTime",
    "fromUnixTimestamp",
    "groupArray",
    "groupUniqArray",
    "has",
    "hasAll",
    "hasAny",
    "ifNull",
    "indexOf",
    "intDiv",
    "IPv4NumToString",
    "isNotNull",
    "isNull",
    "JSONExtract",
    "JSONExtractBool",
    "JSONExtractFloat",
    "JSONExtractInt",
    "JSONExtractString",
    "JSONHas",
    "JSONLength",
    "leftUTF8",
    "lengthUTF8",
    "lowerUTF8",
    "mapContains",
    "mapKeys",
    "mapValues",
    "match",
    "multiIf",
    "multiSearchAny",
    "notEmpty",
    "parseDateTimeBestEffort",
    "parseDateTimeBestEffortOrNull",
    "positionCaseInsensitive",
    "positionCaseInsensitiveUTF8",
    "positionUTF8",
    "quantile",
    "replaceAll",
    "replaceOne",
    "replaceRegexpAll",
    "replaceRegexpOne",
    "reverse",
    "rightUTF8",
    "splitByChar",
    "splitByString",
    "startsWith",
    "substringUTF8",
    "subtractDays",
    "subtractHours",
    "subtractMonths",
    "subtractWeeks",
    "subtractYears",
    "sumIf",
    "toDate",
    "toDate32",
    "toDateTime",
    "toDateTime64",
    "today",
    "toDayOfMonth",
    "toDayOfWeek",
    "toDayOfYear",
    "toDecimal128",
    "toDecimal32",
    "toDecimal64",
    "toFloat32",
    "toFloat64",
    "toHour",
    "toInt128",
    "toInt16",
    "toInt32",
    "toInt64",
    "toInt8",
    "toIPv4",
    "toIPv6",
    "toMinute",
    "toMonday",
    "toMonth",
    "toQuarter",
    "toSecond",
    "toStartOfDay",
    "toStartOfHour",
    "toStartOfInterval",
    "toStartOfMinute",
    "toStartOfMonth",
    "toStartOfQuarter",
    "toStartOfWeek",
    "toStartOfYear",
    "toString",
    "toTime",
    "toTypeName",
    "toUInt16",
    "toUInt32",
    "toUInt64",
    "toUInt8",
    "toUnixTimestamp",
    "toUUID",
    "toYear",
    "toYYYYMM",
    "toYYYYMMDD",
    "trimBoth",
    "tupleElement",
    "uniq",
    "uniqExact",
    "upperUTF8",
    "yesterday",
];

/// The calls the filter panel's Ask may make: see [`select_only`].
pub(super) fn reading_calls(dialect: Dialect) -> impl Iterator<Item = &'static str> {
    let its_own: &[&str] = match dialect {
        Dialect::Duckdb => DUCKDB_READING_CALLS,
        Dialect::Clickhouse => CLICKHOUSE_READING_CALLS,
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => &[],
    };
    READING_CALLS.iter().chain(its_own).copied()
}

/// A query whose results are exported can be run again for all its rows when
/// it only reads (proposal 22): one statement that reads and gives rows, changes
/// nothing and calls nothing in [`ACTING`]. It runs on a [`ReadOnly`] all the same.
pub fn rerunnable(statement: &str, dialect: Dialect) -> Result<&str, Failure> {
    let statement = single(statement)?;
    if sql::reads_two_ways(statement, dialect) {
        return Err(Failure::plain("What's in its /*! … */ can be read two ways, so it isn't run again."));
    }
    if sql::is_write(statement, dialect) {
        return Err(Failure::plain("It changes data, so it isn't run again."));
    }
    if !reads(statement, dialect) {
        // A setting changed on the read-only side's connection, say (23 Dec 2026).
        return Err(Failure::plain("It isn't a query that reads, so it isn't run again."));
    }
    // Not every server that takes it keeps to its read-only side with it: MySQL writes the file.
    let words: Vec<String> = sql::code(statement, dialect)
        .iter()
        .filter(|c| c.is_word())
        .map(|c| statement[c.token.range.clone()].to_ascii_uppercase())
        .collect();
    if into_a_file(&words) {
        return Err(Failure::plain("It writes a file on the server, so it isn't run again."));
    }
    no_side_effects(statement, dialect)?;
    Ok(statement)
}

/// Whether a statement is one that reads and gives rows, by how it starts.
pub(super) fn reads(statement: &str, dialect: Dialect) -> bool {
    let words: Vec<_> = sql::tokens(statement, dialect)
        .into_iter()
        .filter(|t| matches!(t.kind, Kind::Word | Kind::Keyword))
        .take(2)
        .map(|t| (statement[t.range.clone()].to_ascii_uppercase(), t.range.end))
        .collect();
    let word = |at: usize| words.get(at).map(|(w, _)| w.as_str());
    starts_with(statement, dialect, |first| match first {
        "SELECT" | "WITH" | "VALUES" | "TABLE" | "SHOW" | "DESCRIBE" | "DESC" => true,
        // EXPLAIN ANALYZE runs what it explains, and an ANALYZE may be in a version comment
        // or after one.
        "EXPLAIN" => {
            !matches!(word(1), Some("ANALYZE" | "ANALYSE")) && !sql::has_version_comments(statement, dialect)
        }
        "PRAGMA" => match dialect {
            Dialect::Duckdb => word(1).is_some_and(duckdb_reading_pragma),
            Dialect::Clickhouse => false,
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => reading_pragma(&statement[words[0].1..]),
        },
        "FROM" => dialect.from_first(),
        "SUMMARIZE" | "PIVOT" | "PIVOT_WIDER" | "UNPIVOT" | "PIVOT_LONGER" => match dialect {
            Dialect::Duckdb => true,
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Clickhouse => false,
        },
        // `EXISTS t`: whether it's there.
        "EXISTS" => match dialect {
            Dialect::Clickhouse => true,
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => false,
        },
        _ => false,
    })
}

/// DuckDB's PRAGMAs that only tell something: the others set or do something.
fn duckdb_reading_pragma(name: &str) -> bool {
    const TELLING: &[&str] = &[
        "COLLATIONS",
        "DATABASE_LIST",
        "DATABASE_SIZE",
        "EXTENSION_VERSIONS",
        "FUNCTIONS",
        "METADATA_INFO",
        "PLATFORM",
        "SHOW",
        "SHOW_DATABASES",
        "SHOW_TABLES",
        "SHOW_TABLES_EXPANDED",
        "STORAGE_INFO",
        "TABLE_INFO",
        "USER_AGENT",
        "VERSION",
    ];
    TELLING.contains(&name)
}

/// Why Staging and Prod ask before a statement runs (QRY-8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asks {
    /// It changes data or schema, or runs what may.
    Writes,
    /// It isn't known to leave everything as it is. SET GLOBAL and SHUTDOWN are among these.
    MayChange,
}

/// Whether Staging and Prod ask before a statement: about any but those known to leave the
/// data and the server as they are, so that one nobody thought of is asked about too.
///
/// What a SELECT calls isn't looked into: any function may be somebody's own.
pub fn asks(statement: &str, dialect: Dialect) -> Option<Asks> {
    if sql::is_write(statement, dialect) {
        return Some(Asks::Writes);
    }
    if let Some(run) = sql::wrapped(statement, dialect) {
        return asks(run, dialect);
    }
    // `@x` is a variable's name, whatever it's called, and `@@global.x` a setting.
    let code = sql::code(statement, dialect);
    let text = |c: &sql::Code| &statement[c.token.range.clone()];
    let at_sign = |i: Option<usize>| i.and_then(|i| code.get(i)).is_some_and(|c| text(c) == "@");
    let named = |i: usize| at_sign(i.checked_sub(1)) && !at_sign(i.checked_sub(2));
    let words: Vec<String> = code
        .iter()
        .enumerate()
        .filter(|(i, c)| c.is_word() && !named(*i))
        .map(|(_, c)| text(c).to_ascii_uppercase())
        .collect();
    let firsts = sql::first_words(statement, dialect);
    let known = firsts.iter().all(|first| {
        let first = first.to_ascii_uppercase();
        let from = words.iter().position(|w| *w == first).unwrap_or(0);
        changes_nothing(&words[from..], statement, dialect)
    });
    (!known).then_some(Asks::MayChange)
}

/// Whether a window's lists of tables, views and functions are to be read again after a
/// statement: after any but those known to change nothing or only rows, so that a CALL that
/// makes a table counts too. As above, what a SELECT calls isn't looked into.
pub fn may_change_lists(statement: &str, dialect: Dialect) -> bool {
    const ROWS: [&str; 6] = ["DELETE", "INSERT", "MERGE", "REPLACE", "TRUNCATE", "UPDATE"];
    let only_rows = || {
        let firsts = sql::first_words(statement, dialect);
        firsts.iter().all(|first| ROWS.iter().any(|word| word.eq_ignore_ascii_case(first)))
    };
    asks(statement, dialect).is_some() && !only_rows()
}

/// Whether a query tab's names without a schema may be looked for somewhere else after a
/// statement, so that the server is asked where. Too often does no harm. A function that sets
/// the path isn't known from a SELECT that calls it.
pub fn may_move_path(statement: &str, dialect: Dialect) -> bool {
    match dialect {
        Dialect::Postgres | Dialect::Duckdb => {}
        // They have none.
        Dialect::Mysql | Dialect::Sqlite | Dialect::Clickhouse => return false,
    }
    let words: Vec<String> = sql::code(statement, dialect)
        .iter()
        .filter(|c| c.is_word())
        .map(|c| statement[c.token.range.clone()].to_ascii_uppercase())
        .collect();
    let word = |i: usize| words.get(i).map_or("", String::as_str);
    match word(0) {
        // Asking is a query, which these have to come before in a transaction.
        "SET" => {
            !matches!((word(1), word(2)), ("TRANSACTION" | "CONSTRAINTS", _) | ("SESSION", "CHARACTERISTICS"))
        }
        "RESET" | "DISCARD" | "USE" | "PRAGMA" | "CALL" | "DO" | "EXECUTE" => true,
        "CREATE" | "ALTER" | "DROP" => words.iter().any(|w| w == "SCHEMA"),
        _ => words.iter().any(|w| w == "SET_CONFIG"),
    }
}

/// Whether a query's rows go to a file on the server: `INTO OUTFILE`, and MySQL's `INTO DUMPFILE`.
fn into_a_file(words: &[String]) -> bool {
    words.windows(2).any(|w| w[0] == "INTO" && ["OUTFILE", "DUMPFILE"].contains(&w[1].as_str()))
}

/// Whether a statement, by its words, is one that leaves the data and the server as they are. It
/// may read, steer a transaction, or set something that only its own connection has.
fn changes_nothing(words: &[String], statement: &str, dialect: Dialect) -> bool {
    let word = |i: usize| words.get(i).map_or("", String::as_str);
    let has = |any: &[&str]| words.iter().any(|w| any.contains(&w.as_str()));
    match word(0) {
        // To a file on the server, on MySQL.
        "SELECT" | "WITH" | "VALUES" | "TABLE" => !into_a_file(words),
        "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "ANALYZE" | "USE" => true,
        "BEGIN" | "COMMIT" | "END" | "ABORT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" => true,
        "PREPARE" | "DEALLOCATE" => true,
        // Not START REPLICA.
        "START" => word(1) == "TRANSACTION",
        "SET" => match dialect {
            Dialect::Mysql => {
                !has(&["GLOBAL", "PERSIST", "PERSIST_ONLY"])
                    && word(1) != "PASSWORD"
                    && (word(1), word(2)) != ("DEFAULT", "ROLE")
            }
            // The role someone signs in with from now on.
            Dialect::Clickhouse => (word(1), word(2)) != ("DEFAULT", "ROLE"),
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb => true,
        },
        // MySQL's are the server's: its logs, its replication. ClickHouse has none.
        "RESET" => match dialect {
            Dialect::Mysql | Dialect::Clickhouse => false,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb => true,
        },
        "PRAGMA" => reads(statement, dialect),
        other => {
            let its_own: &[&str] = match dialect {
                Dialect::Postgres => &[
                    "CHECKPOINT",
                    "CLOSE",
                    "DECLARE",
                    "DISCARD",
                    "FETCH",
                    "LISTEN",
                    "LOAD",
                    "MOVE",
                    "NOTIFY",
                    "UNLISTEN",
                ],
                Dialect::Mysql => {
                    &["CHECK", "CHECKSUM", "GET", "HANDLER", "HELP", "RESIGNAL", "SIGNAL", "UNLOCK", "XA"]
                }
                Dialect::Sqlite => &["ATTACH", "DETACH"],
                Dialect::Clickhouse => &["CHECK", "EXISTS", "FROM"],
                Dialect::Duckdb => &[
                    "ATTACH",
                    "CHECKPOINT",
                    "DETACH",
                    "FORCE",
                    "FROM",
                    "INSTALL",
                    "LOAD",
                    "PIVOT",
                    "PIVOT_LONGER",
                    "PIVOT_WIDER",
                    "SUMMARIZE",
                    "UNPIVOT",
                ],
            };
            its_own.contains(&other)
        }
    }
}

/// What follows SQLite's PRAGMA: it reads a setting when that's named alone;
/// given a value, by `=` or in brackets, it sets one, except the pragmas below,
/// whose bracket names a table or an index to describe. A few act when named alone.
fn reading_pragma(rest: &str) -> bool {
    const DESCRIBING: &[&str] = &[
        "table_info",
        "table_xinfo",
        "table_list",
        "index_list",
        "index_info",
        "index_xinfo",
        "foreign_key_list",
        "foreign_key_check",
        "integrity_check",
        "quick_check",
    ];
    const ACTING_ALONE: &[&str] = &["optimize", "shrink_memory", "incremental_vacuum", "wal_checkpoint"];
    let rest = rest.trim_start();
    // A schema's name may come first: PRAGMA main.table_info(t).
    let plain = |name: &str| !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_');
    let rest = rest.split_once('.').filter(|(schema, _)| plain(schema)).map_or(rest, |(_, r)| r);
    let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_')).unwrap_or(rest.len());
    let (name, after) = (rest[..end].to_ascii_lowercase(), rest[end..].trim());
    if after.is_empty() {
        !ACTING_ALONE.contains(&name.as_str())
    } else {
        after.starts_with('(') && DESCRIBING.contains(&name.as_str())
    }
}

/// What the filter panel's Ask may run on the database, stricter than
/// [`countable`] as nobody has seen it before it runs: one statement that's a
/// plain SELECT, taking no locks, whose only calls are [`reading_calls`].
/// Anything else, or anything that can't be read for certain, isn't run.
fn select_only(query: &str, dialect: Dialect) -> Result<&str, Failure> {
    let query = countable(query, dialect)?;
    let refused = || Failure::plain("That isn't only a SELECT, so it wasn't run.");
    // A server may read a backslash in a string differently from the tokens below.
    if query.contains('\\') {
        return Err(refused());
    }
    let tokens: Vec<Token> =
        sql::tokens(query, dialect).into_iter().filter(|t| t.kind != Kind::Space).collect();
    let text = |at: usize| tokens.get(at).map_or("", |t: &Token| &query[t.range.clone()]);
    let is = |at: usize, word: &str| text(at).eq_ignore_ascii_case(word);
    // MySQL runs what's in /*! ... */.
    if !is(0, "SELECT") || tokens.iter().any(|t| t.kind == Kind::Comment) {
        return Err(refused());
    }
    for (at, token) in tokens.iter().enumerate() {
        if is(at, "FOR") && (is(at + 1, "SHARE") || is(at + 1, "KEY")) {
            return Err(refused());
        }
        if text(at + 1) != "(" || matches!(token.kind, Kind::Punct | Kind::Number) {
            continue;
        }
        let word = text(at);
        let plain = matches!(token.kind, Kind::Word | Kind::Keyword);
        // `other.lower(` or `"lower"(` isn't the one that's known.
        let of_a_schema = at > 0 && text(at - 1) == ".";
        let known =
            NOT_CALLS.iter().copied().chain(reading_calls(dialect)).any(|k| k.eq_ignore_ascii_case(word));
        if !(plain && known && !of_a_schema) {
            return Err(Failure::plain(format!("It calls {word}, which isn't run from here.")));
        }
    }
    Ok(query)
}

/// Calls a filter may not make, beyond [`ACTING`]: these run SQL handed to them
/// as text, or a command on the server. See [`filter_text`].
const FILTER_ACTING: &[&str] = &[
    "query_to_xml",
    "query_to_xml_and_xmlschema",
    "query_to_xmlschema",
    "sys_eval",
    "sys_exec",
    "ts_rewrite",
    "ts_stat",
];

/// What's in the Filters bar, whoever wrote it, before ↩ runs it (AI-11). The
/// connection is read-only, but a call can get round that, and a list can't know
/// every call: so this names what's known to, and someone's own functions still
/// run, read-only. Only calls count, so a column called `sleep` is fine.
pub(super) fn filter_text(text: &str, dialect: Dialect) -> Result<(), Failure> {
    if let Some(problem) = clause::problem(text, dialect) {
        return Err(Failure::plain(problem));
    }
    let tokens: Vec<Token> =
        sql::tokens(text, dialect).into_iter().filter(|t| t.kind != Kind::Space).collect();
    for pair in tokens.windows(2) {
        let [name, bracket] = pair else { continue };
        if &text[bracket.range.clone()] != "("
            || !matches!(name.kind, Kind::Word | Kind::Keyword | Kind::Quoted | Kind::Str)
        {
            continue;
        }
        let word = text[name.range.clone()].trim_matches(['"', '`', '[', ']', '\'']);
        let listed =
            acts_when_called(word, dialect) || FILTER_ACTING.iter().any(|f| f.eq_ignore_ascii_case(word));
        // dblink's are many, and connect elsewhere. A backslash may be spelling a name in U&"...".
        if listed || word.to_ascii_lowercase().starts_with("dblink") || word.contains('\\') {
            return Err(Failure::plain(format!("It calls {word}, which isn't run from here.")));
        }
    }
    Ok(())
}

fn no_side_effects(statement: &str, dialect: Dialect) -> Result<(), Failure> {
    let code = sql::code(statement, dialect);
    let text = |c: &sql::Code| &statement[c.token.range.clone()];
    for (at, one) in code.iter().enumerate() {
        if !(one.is_word() || one.token.kind == Kind::Quoted) {
            continue;
        }
        let word = text(one).trim_matches(|c| c == '"' || c == '`' || c == '[' || c == ']');
        // The bracket comes next, or once what a server may skip is skipped.
        let after = &code[at + 1..];
        let next = after.iter().position(|c| c.within.is_none()).map_or(after, |end| &after[..=end]);
        let called = next.iter().any(|c| text(c) == "(");
        if ACTING.iter().any(|f| f.eq_ignore_ascii_case(word)) || called && acts_when_called(word, dialect) {
            return Err(Failure::plain(format!("It calls {word}, which isn't run from here.")));
        }
    }
    Ok(())
}

/// One statement without its trailing `;`, or a refusal.
fn single(sql: &str) -> Result<&str, Failure> {
    let trimmed = sql.trim();
    let trimmed = trimmed.strip_suffix(';').unwrap_or(trimmed).trim_end();
    if trimmed.is_empty() {
        Err(Failure::plain("There's no SQL to check."))
    } else if trimmed.contains(';') {
        Err(Failure::plain("Only one statement at a time is checked."))
    } else {
        Ok(trimmed)
    }
}

/// Whether a statement starts with a word that's `one`, in capitals, whatever a server skips
/// of what's before it ([`sql::first_words`]).
fn starts_with(statement: &str, dialect: Dialect, one: impl Fn(&str) -> bool) -> bool {
    let firsts = sql::first_words(statement, dialect);
    !firsts.is_empty() && firsts.iter().all(|first| one(&first.to_ascii_uppercase()))
}

/// Runs one checked statement in a transaction that is rolled back, on a
/// connection of its own, keeping the first `keep` rows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Check {
    Explain,
    Count,
}

async fn read_only(session: &Session, sql: &str, keep: usize, check: Check) -> Result<Outcome, Failure> {
    read_only_within(session, sql, keep, check, TIME_LIMIT).await.map_err(Failure::from)
}

/// Why a read-only check gave no answer.
#[derive(Debug)]
pub(crate) enum Unanswered {
    /// It ran past its time limit: the server stopped it, or no answer came back in time.
    TookTooLong(Duration),
    Failed(Failure),
}

impl From<Failure> for Unanswered {
    fn from(failure: Failure) -> Self {
        Unanswered::Failed(failure)
    }
}

impl From<Unanswered> for Failure {
    fn from(why: Unanswered) -> Self {
        match why {
            Unanswered::TookTooLong(limit) => {
                Failure::plain(format!("It took longer than {} s.", limit.as_secs()))
            }
            Unanswered::Failed(failure) => failure,
        }
    }
}

async fn read_only_within(
    session: &Session,
    sql: &str,
    keep: usize,
    check: Check,
    within: Duration,
) -> Result<Outcome, Unanswered> {
    let work = async { session.driver().check(sql, keep, check, within).await };
    // The server's own limit should stop it first; this covers a stuck network.
    tokio::time::timeout(within + within / 3, work).await.map_err(|_| Unanswered::TookTooLong(within))?
}

/// A plan as text: PostgreSQL's, DuckDB's and ClickHouse's lines as they are, MySQL's table as rows of
/// `column: value`, SQLite's steps indented under their parents.
fn plan_text(outcome: &Outcome, dialect: Dialect) -> String {
    let value =
        |row: &[Option<Box<str>>], i: usize| row.get(i).cloned().flatten().unwrap_or_else(|| "NULL".into());
    let mut lines: Vec<String> = match dialect {
        Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => {
            outcome.rows.iter().map(|row| value(row, 0).into()).collect()
        }
        Dialect::Mysql => outcome
            .rows
            .iter()
            .map(|row| {
                outcome
                    .columns
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| row.get(*i).is_some_and(Option::is_some))
                    .map(|(i, name)| format!("{name}: {}", value(row, i)))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .collect(),
        Dialect::Sqlite => {
            // id, parent, notused, detail
            let mut depth: BTreeMap<String, usize> = BTreeMap::new();
            outcome
                .rows
                .iter()
                .map(|row| {
                    let (id, parent) = (value(row, 0).to_string(), value(row, 1).to_string());
                    let level = depth.get(&parent).map_or(0, |d| d + 1);
                    depth.insert(id, level);
                    format!("{}{}", "  ".repeat(level), value(row, 3))
                })
                .collect()
        }
    };
    if outcome.total as usize > outcome.rows.len() {
        lines.push(format!("… {} more lines", outcome.total as usize - outcome.rows.len()));
    }
    lines.join("\n")
}

/// Where a table's foreign keys point. Names and types, no rows.
#[derive(Default)]
pub struct References {
    /// As the AI is told it when writing a filter on that table: each key, and the columns
    /// of the table it points at.
    pub text: String,
    /// The tables that tells of, and their columns.
    pub tables: Vec<(TableRef, Vec<Column>)>,
}

/// Where a table's foreign keys point. Those past `budget` characters are left out.
pub async fn references(reader: &ReadOnly, table: &TableRef, budget: usize) -> Result<References, Failure> {
    let session = reader.as_session();
    let keys = super::structure::structure(session, table).await?.foreign_keys;
    let mut out = References::default();
    let mut told = BTreeSet::new();
    for key in keys {
        let target = match key.target_columns.as_slice() {
            [] => key.target_label.clone(),
            columns => format!("{} ({})", key.target_label, columns.join(", ")),
        };
        let mut block = format!("{} references {target}\n", key.columns.join(", "));
        // A second key to the same table needs no second list.
        let columns = if told.insert(key.target_label.clone()) {
            browse::columns(session, &key.target).await.unwrap_or_default()
        } else {
            Vec::new()
        };
        for column in &columns {
            block.push_str(&format!("  {} {}\n", column.name, short_enums(&column.type_name)));
        }
        if out.text.len() + block.len() > budget {
            break;
        }
        out.text.push_str(&block);
        if !columns.is_empty() {
            out.tables.push((key.target, columns));
        }
    }
    Ok(out)
}

/// The schema as the AI is told it: the server, then each table with its
/// columns, keys and indexes, cut once it passes `budget` characters (the
/// rest of the tables are then only named).
pub async fn schema_text(session: &Session, budget: usize) -> Result<String, Failure> {
    let tables = browse::tables(session).await?;
    let mut out = format!("{}\n\n", server_version(session).await?);
    let details = session.catalog().schema_details().await?;
    let mut cut = Vec::new();
    for info in &tables {
        let key = (info.table.schema.clone().unwrap_or_default(), info.table.name.clone());
        let lines = details.0.get(&key).map(Vec::as_slice).unwrap_or_default();
        let block = table_block(info, lines, session.dialect());
        if out.len() + block.len() > budget {
            cut.push(info.label.as_str());
        } else {
            out.push_str(&block);
        }
    }
    if !cut.is_empty() {
        out.push_str(&format!(
            "({} more tables, named here without their columns: {})\n",
            cut.len(),
            cut.join(", ")
        ));
    }
    Ok(out)
}

/// The schema as `schema_text` wrote it, without the tables' sizes, which
/// move with the rows: two schemas alike here are the same schema.
pub fn schema_shape(text: &str) -> String {
    text.lines()
        .map(|line| match line.rfind(", about ") {
            Some(at)
                if line.ends_with(" rows)")
                    && line[at + 8..line.len() - 6].bytes().all(|b| b.is_ascii_digit()) =>
            {
                format!("{})", &line[..at])
            }
            _ => line.to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A short mark that changes whenever the schema `schema_text` reads does,
/// read far faster than the schema itself; the same mark means the schema
/// read before is still the schema. It may change when the schema hasn't (a
/// TRUNCATE gives a table new storage), never the other way round.
pub async fn schema_mark(session: &Session) -> Result<Option<String>, Failure> {
    let mark = session.catalog().schema_mark().await?;
    Ok(Some(mark))
}

/// Each table's lines, by (schema, table).
#[derive(Default)]
pub(crate) struct Details(BTreeMap<(String, String), Vec<String>>);

impl Details {
    pub(crate) fn add(&mut self, table: (String, String), line: String) {
        self.0.entry(table).or_default().push(line);
    }
}

fn table_block(info: &TableInfo, lines: &[String], dialect: Dialect) -> String {
    match dialect {
        // SQLite's lines are its CREATE statements, as written.
        Dialect::Sqlite => return lines.iter().map(|l| format!("{l};\n")).collect::<String>() + "\n",
        Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => {}
    }
    let kind = match (info.table.is_view, info.materialized) {
        (true, true) => "materialized view",
        (true, false) => "view",
        (false, _) if info.dictionary => "dictionary",
        (false, _) => "table",
    };
    let rows = match info.estimated_rows {
        Some(n) if !info.table.is_view => format!(", about {n} rows"),
        _ => String::new(),
    };
    let mut block = format!("{} ({kind}{rows})\n", info.label);
    for line in lines {
        block.push_str("  ");
        block.push_str(line);
        block.push('\n');
    }
    block.push('\n');
    block
}

async fn server_version(session: &Session) -> Result<String, Failure> {
    session.catalog().server_version().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::TestPool;
    use crate::model::{Draft, Driver};

    /// The schema the AI reads: a table's lines under its name and kind, with
    /// its size; SQLite's are its own CREATE statements, as written.
    #[test]
    fn each_database_s_tables_are_laid_out_for_the_ai() {
        let info = TableInfo {
            table: TableRef { schema: None, name: "orders".into(), is_view: false },
            label: "orders".into(),
            estimated_rows: Some(120),
            materialized: false,
            dictionary: false,
            partition_of: None,
        };
        let lines = ["id bigint".to_owned(), "total numeric".to_owned()];
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Duckdb] {
            assert_eq!(
                table_block(&info, &lines, d),
                "orders (table, about 120 rows)\n  id bigint\n  total numeric\n\n"
            );
        }
        assert_eq!(table_block(&info, &lines, Dialect::Sqlite), "id bigint;\ntotal numeric;\n\n");
    }

    async fn sample() -> (tempfile::TempDir, Session) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("check.sqlite3");
        crate::sample::create_sqlite(&path, 25).await.unwrap();
        let mut d = Draft::new();
        d.set_driver(Driver::Sqlite);
        d.path = path.display().to_string();
        let (session, _) = crate::db::open(&d.to_config(false).unwrap(), None).await.unwrap();
        (dir, session)
    }

    #[test]
    fn what_the_ask_button_may_run_is_only_a_select() {
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse] {
            for fine in [
                "SELECT (SELECT 1 FROM subject WHERE lower(name) = lower('maths') LIMIT 1), (SELECT 1 FROM t WHERE a = 'b' LIMIT 1)",
                "SELECT DISTINCT name FROM subject WHERE name IS NOT NULL ORDER BY 1 LIMIT 9",
                "SELECT (SELECT count(*) FROM t), (SELECT count(*) FROM t WHERE (a NOT IN (SELECT id FROM s WHERE b LIKE '%x%') AND coalesce(c, 0) > 1 AND (d = 1 OR NOT (e = 2))))",
                "SELECT count(*) FROM t WHERE created > date_trunc('month', now()) AND b IN ('x', 'y')",
                // Words in a value are only words.
                "SELECT 1 FROM t WHERE a = 'delete pg_sleep(30) drop'",
            ] {
                assert_eq!(select_only(fine, d).map_err(|f| f.message), Ok(fine), "{d:?}");
            }
            for refused in [
                // Anything but a SELECT.
                "DELETE FROM t",
                "UPDATE t SET a = 1",
                "INSERT INTO t VALUES (1)",
                "REPLACE INTO t VALUES (1)",
                "DROP TABLE t",
                "TRUNCATE t",
                "ALTER TABLE t ADD c int",
                "CREATE TABLE x (a int)",
                "GRANT ALL ON t TO me",
                "SET a = 1",
                "CALL p()",
                "COPY t TO '/tmp/x'",
                "PRAGMA query_only = OFF",
                "ATTACH 'x' AS y",
                "EXPLAIN ANALYZE DELETE FROM t",
                "BEGIN",
                "WITH x AS (SELECT 1) SELECT * FROM x",
                "WITH d AS (DELETE FROM t RETURNING id) SELECT * FROM d",
                // A SELECT with something else in it.
                "SELECT 1; DELETE FROM t",
                "SELECT 1 FROM (DELETE FROM t RETURNING id) x",
                "SELECT * INTO copy FROM t",
                "SELECT 1 INTO OUTFILE '/tmp/x'",
                "SELECT * FROM t FOR UPDATE",
                "SELECT * FROM t FOR NO KEY UPDATE",
                "SELECT * FROM t FOR SHARE",
                "SELECT * FROM t FOR KEY SHARE",
                "SELECT * FROM t LOCK IN SHARE MODE",
                // Calls nobody's vouched for: they might do anything, or send rows anywhere.
                "SELECT pg_terminate_backend(1)",
                "SELECT 1 FROM t WHERE dblink('host=x', 'select 1') IS NULL",
                "SELECT query_to_xml('delete from t', true, true, '')",
                "SELECT my_own_function(a) FROM t",
                "SELECT 1 FROM generate_series(1, 3)",
                "SELECT sleep (30)",
                "SELECT pg_catalog.pg_sleep(1)",
                "SELECT someone.lower('x')",
                "SELECT \"lower\"('x')",
                "SELECT `lower`('x')",
                "SELECT 'lower'('x')",
                "SELECT 1 OPERATOR(pg_catalog.+) 2",
                // What a server might read differently from us.
                "SELECT 1 /* a */",
                "SELECT 1 /*! , sleep(30) */",
                "SELECT 1 -- a",
                "SELECT 'a\\' OR sleep(30) OR '",
                "SELECT E'a\\'' OR pg_sleep(30) = '",
            ] {
                assert!(select_only(refused, d).is_err(), "{d:?}: {refused}");
            }
        }
    }

    #[test]
    fn what_the_filters_bar_may_call() {
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse] {
            for fine in [
                "",
                "plan = 'scale' AND mrr > 300",
                "lower(name) = 'x' OR coalesce(mrr, 0) > 1",
                // Only calls count: a name, or words in a value, are only that.
                "sleep > 8",
                "benchmark = 1 AND dblink_id = 3",
                "name = 'dblink_exec(1) and pg_sleep(30)'",
                // Someone's own function runs, read-only.
                "my_own_function(id) = 1",
                "id DESC",
                "my_rank(id) DESC, name",
            ] {
                assert_eq!(filter_text(fine, d).map_err(|f| f.message), Ok(()), "{d:?}: {fine}");
            }
            for refused in [
                "pg_sleep(1) IS NULL",
                "PG_SLEEP (1) IS NULL",
                "pg_catalog.pg_sleep(1) IS NULL",
                "set_config('default_transaction_read_only', 'off', false) = 'off'",
                "pg_terminate_backend(1)",
                "dblink('host=x', 'select 1') IS NULL",
                "dblink_exec('host=x', 'delete from t') = 'x'",
                "dblink_connect('host=x') = 'OK'",
                "dblink_send_query('c', 'delete from t') = 1",
                "query_to_xml('select 1', true, true, '') IS NULL",
                "ts_stat('select 1') IS NULL",
                "load_file('/etc/passwd') IS NULL",
                "load_extension('x') = 1",
                "id IN (SELECT dblink_exec('x', 'y'))",
                "sleep(30) DESC",
                // What can't be one clause.
                "a = 1; DELETE FROM t",
                "a = 1 -- b",
                "a = 1 /* b */",
                "a = 1)",
            ] {
                assert!(filter_text(refused, d).is_err(), "{d:?}: {refused}");
            }
        }
        for refused in [
            "\"pg_sleep\"(1) IS NULL",
            "\"DBLINK_EXEC\"('x', 'y') = 'z'",
            "U&\"dblink\\005fexec\"('x', 'y') = 'z'",
        ] {
            assert!(filter_text(refused, Dialect::Postgres).is_err(), "{refused}");
        }
    }

    #[tokio::test]
    async fn explain_shows_the_plan_without_running_a_change() {
        let (_dir, session) = sample().await;
        let plan = explain(&session, "delete from customers where id < 10;").await.unwrap();
        assert!(plan.text.to_lowercase().contains("customers"), "{}", plan.text);
        let Some(TestPool::Sqlite(pool)) = session.driver().test_pool() else { unreachable!() };
        let left: i64 = sqlx::query_scalar("select count(*) from customers").fetch_one(pool).await.unwrap();
        assert_eq!(left, 25);
    }

    /// What's after a lone return, or after a `$$` that ends a name, is run on PostgreSQL and
    /// DuckDB, so it's checked there (until 24 Dec 2026 it passed for a comment, or text).
    #[test]
    fn nothing_that_runs_passes_for_a_comment_or_text() {
        for d in [Dialect::Postgres, Dialect::Duckdb] {
            for hidden in [
                "SELECT 1 -- a\r, nextval('s')",
                "SELECT 1 AS €$$, nextval('s') AS b$$",
                "SELECT 1 AS €$$; DELETE FROM t; SELECT 2 AS b$$",
            ] {
                assert!(countable(hidden, d).is_err(), "{d:?}: {hidden:?}");
            }
        }
        for d in [Dialect::Mysql, Dialect::Sqlite] {
            assert!(countable("SELECT 1 -- a\r, sleep(30)", d).is_ok(), "{d:?}: that's a comment there");
        }
    }

    /// MySQL runs what's in `/*! … */`, on some versions and not on others, so what's checked
    /// has to pass whichever reads it. A count, which the AI writes, has none at all.
    #[test]
    fn nothing_that_runs_hides_in_a_mysql_version_comment() {
        let my = Dialect::Mysql;
        for hidden in [
            "SELECT 1 /*! , sleep(30) */",
            "SELECT 1 /*!50000 , benchmark(9, 1) */",
            "SELECT sleep /*!50000 (30) */",
            "SELECT sleep /*!99999 (1) x */ (30)",
            "SELECT 1 /*! INTO OUTFILE 'x' */",
            "SELECT 1 /*!99999 ' */ , sleep(30) /* ' */",
            "SELECT 1 /*!99999 ' */ /*!50000 , sleep(30) */ /* ' */",
            "/*!50000 DELETE FROM t */",
            "/*!50000 DELETE */ FROM t",
            "/*M! DELETE */ FROM t",
            "/*!80018 ANALYZE */ SELECT 1",
            "/*!50000 SET */ a = 1",
        ] {
            assert!(countable(hidden, my).is_err(), "count: {hidden}");
            assert!(select_only(hidden, my).is_err(), "select: {hidden}");
            // EXPLAIN shows a change's plan without making it; and writing to a file, or a
            // variable, isn't theirs to refuse, in a comment or out of it.
            if !hidden.contains("DELETE") && !hidden.contains("INTO") {
                assert!(explainable(hidden, my).is_err(), "explain: {hidden}");
            }
            if !hidden.contains("INTO") {
                assert!(rerunnable(hidden, my).is_err(), "export: {hidden}");
            }
        }
        for hidden in ["EXPLAIN /*!80018 ANALYZE */ SELECT 1", "EXPLAIN /*!99999 x */ ANALYZE DELETE FROM t"]
        {
            assert!(rerunnable(hidden, my).is_err(), "export: {hidden}");
        }
        for reads in [
            "SELECT /*!40001 SQL_NO_CACHE */ * FROM t",
            "SELECT * FROM t /*!50000 FORCE INDEX (a) */ WHERE a = 1",
            "/*!50000 SELECT */ 1 /*! , lower('A') */",
            "/*M!999999\\- enable the sandbox mode */ SELECT 1",
        ] {
            assert_eq!(rerunnable(reads, my).map_err(|f| f.message), Ok(reads));
            assert_eq!(explainable(reads, my).map_err(|f| f.message), Ok(reads));
        }
        assert!(countable("SELECT count(*) FROM t /*!50000 FORCE INDEX (a) */", my).is_err());
        assert!(countable("SELECT count(*) FROM t /* why */", my).is_ok());
    }

    #[tokio::test]
    async fn counts_come_back_and_only_reads_are_counted() {
        let (_dir, session) = sample().await;
        assert_eq!(count(&session, "select count(*) from customers where id <= 12").await.unwrap(), 12);
        for refused in [
            "delete from customers",
            "select count(*) from customers; delete from customers",
            "select 1; ",
            "with d as (delete from customers returning 1) select count(*) from d",
            "select count(*) into totals from customers",
            "select count(*) from customers for update",
            "select pg_sleep(30)",
        ] {
            let result = count(&session, refused).await;
            if refused == "select 1; " {
                assert_eq!(result.unwrap(), 1, "a trailing ; is fine");
            } else {
                assert!(result.is_err(), "{refused} should be refused");
            }
        }
        let Some(TestPool::Sqlite(pool)) = session.driver().test_pool() else { unreachable!() };
        let left: i64 = sqlx::query_scalar("select count(*) from customers").fetch_one(pool).await.unwrap();
        assert_eq!(left, 25);
    }

    #[test]
    fn explain_never_reaches_analyze() {
        assert!(explainable("analyze select 1", Dialect::Postgres).is_err());
        assert!(explainable("explain analyze delete from t", Dialect::Postgres).is_err());
        assert!(explainable("select 1; drop table t", Dialect::Postgres).is_err());
        assert!(explainable("create index i on t (a)", Dialect::Postgres).is_err());
        assert_eq!(explainable("  select 1 ;\n", Dialect::Postgres).unwrap(), "select 1");
    }

    #[tokio::test]
    async fn the_schema_names_tables_columns_and_keys() {
        let (_dir, session) = sample().await;
        let text = schema_text(&session, 100_000).await.unwrap();
        assert!(text.starts_with("SQLite 3."), "{text}");
        assert!(text.contains("CREATE TABLE customers"), "{text}");
        let short = schema_text(&session, 60).await.unwrap();
        assert!(short.contains("more tables, named here without their columns: "), "{short}");
    }

    /// The mark holds while only rows change, and moves with the schema.
    #[tokio::test]
    async fn the_schema_mark_moves_with_the_schema_not_the_rows() {
        let (_dir, session) = sample().await;
        let Some(TestPool::Sqlite(pool)) = session.driver().test_pool() else { unreachable!() };
        let before = schema_mark(&session).await.unwrap();
        assert!(before.is_some());
        sqlx::raw_sql("INSERT INTO plans VALUES (4, 'extra', 5, 3)").execute(pool).await.unwrap();
        assert_eq!(schema_mark(&session).await.unwrap(), before);
        sqlx::raw_sql("CREATE INDEX plans_seats ON plans (seats)").execute(pool).await.unwrap();
        assert_ne!(schema_mark(&session).await.unwrap(), before);
    }

    /// Two schemas whose tables differ only in their sizes are the same.
    #[test]
    fn a_schema_s_shape_leaves_out_the_tables_sizes() {
        let one =
            "PostgreSQL 18\n\npublic.t (table, about 120 rows)\n  id int\n\npublic.v (view)\n  id int\n";
        let two = one.replace("about 120 rows", "about 9 rows");
        assert_eq!(schema_shape(one), schema_shape(&two));
        assert_eq!(
            schema_shape(one),
            "PostgreSQL 18\n\npublic.t (table)\n  id int\n\npublic.v (view)\n  id int"
        );
        assert_ne!(schema_shape(one), schema_shape(&one.replace("id int", "id bigint")));
        // A name that only reads like a size stays.
        assert!(schema_shape("t (table, about x rows)").contains("about x rows"));
    }

    #[test]
    fn pg_costs_are_read_from_the_top_line() {
        let plan = "Sort  (cost=912400.10..912400.11 rows=3 width=48)\n  ->  Seq Scan on customers";
        assert_eq!(pg_cost(plan), Some(912400.11));
        assert_eq!(pg_cost("Result"), None);
    }

    /// An export runs a query again only when it reads and gives rows: never one
    /// that changes a setting on the read-only side's connection (23 Dec 2026).
    #[test]
    fn an_export_reruns_only_what_reads() {
        let all = [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse];
        for d in all {
            for reads in [
                "SELECT * FROM t",
                "select 1;",
                "  WITH x AS (SELECT 1) SELECT * FROM x",
                "VALUES (1), (2)",
                "TABLE t",
                "SHOW TABLES",
                "EXPLAIN SELECT * FROM t",
                "/* why */ SELECT 1",
            ] {
                assert!(rerunnable(reads, d).is_ok(), "{d:?}: {reads}");
            }
            for acts in [
                "SET SESSION TRANSACTION READ WRITE",
                "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
                "SET default_transaction_read_only = off",
                "set autocommit = 0",
                "RESET ALL",
                "BEGIN",
                "COMMIT",
                "START TRANSACTION",
                "LOCK TABLE t",
                "USE other",
                "CALL p()",
                "DO 1",
                "ANALYZE t",
                "VACUUM",
                "CHECKPOINT",
                "LISTEN x",
                "NOTIFY x",
                "EXPLAIN ANALYZE SELECT * FROM t",
                "EXPLAIN ANALYSE DELETE FROM t",
                "DELETE FROM t",
                "SELECT 1; DELETE FROM t",
            ] {
                assert!(rerunnable(acts, d).is_err(), "{d:?}: {acts}");
            }
        }
        // SQLite's PRAGMA: reading a setting, or describing a table, re-runs.
        for reads in [
            "PRAGMA query_only",
            "PRAGMA journal_mode",
            "PRAGMA table_info(t)",
            "pragma main.table_info(\"t\")",
            "PRAGMA table_info('a.b')",
            "PRAGMA index_list(t)",
            "PRAGMA foreign_key_list(t)",
            "PRAGMA integrity_check",
            "/* first */ PRAGMA table_list",
        ] {
            assert!(rerunnable(reads, Dialect::Sqlite).is_ok(), "{reads}");
        }
        // Given a value, any way it's written, it sets one; some act alone.
        for acts in [
            "PRAGMA query_only = 0",
            "PRAGMA query_only=OFF",
            "PRAGMA query_only(0)",
            "PRAGMA query_only = 0.0",
            "PRAGMA main.query_only = 0",
            "PRAGMA \"query_only\" = 0",
            "/* first */ PRAGMA query_only = 0",
            "PRAGMA foreign_keys = OFF",
            "PRAGMA optimize",
            "PRAGMA wal_checkpoint(TRUNCATE)",
            "PRAGMA incremental_vacuum",
            "PRAGMA shrink_memory",
        ] {
            assert!(rerunnable(acts, Dialect::Sqlite).is_err(), "{acts}");
        }
    }

    #[test]
    fn the_lists_are_read_again_after_what_may_change_them() {
        for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse] {
            for sql in [
                "CREATE TABLE t (a INT)",
                "/* new */ create view v as select 1",
                "ALTER TABLE t RENAME TO u",
                "DROP TABLE t",
                "CALL makes_a_table()",
                "FROBNICATE t",
            ] {
                assert!(may_change_lists(sql, d), "{d:?}: {sql}");
            }
            for sql in [
                "SELECT 'CREATE TABLE t'",
                "WITH x AS (SELECT 1) SELECT * FROM x",
                "INSERT INTO t VALUES (1)",
                "update t set a = 1",
                "DELETE FROM t",
                "REPLACE INTO t VALUES (1)",
                "EXPLAIN SELECT 1",
                "BEGIN",
                "COMMIT",
                "SET a = 1",
                "",
            ] {
                assert!(!may_change_lists(sql, d), "{d:?}: {sql}");
            }
        }
        for (d, sql) in [
            (Dialect::Postgres, "SELECT * INTO b FROM a"),
            (Dialect::Postgres, "EXPLAIN ANALYZE CREATE TABLE b AS SELECT 1"),
            (Dialect::Postgres, "DO $$ BEGIN CREATE TABLE b (); END $$"),
            (Dialect::Postgres, "IMPORT FOREIGN SCHEMA a FROM SERVER b INTO c"),
            (Dialect::Mysql, "RENAME TABLE a TO b"),
            (Dialect::Mysql, "/*!50001 CREATE VIEW v AS SELECT 1 */"),
            (Dialect::Duckdb, "IMPORT DATABASE 'all'"),
        ] {
            assert!(may_change_lists(sql, d), "{d:?}: {sql}");
        }
    }

    /// Staging and Prod ask about all but what's known, so each database's everyday statements
    /// have to be: a new one's are added here.
    #[test]
    fn everyday_statements_aren_t_asked_about_and_the_rest_are() {
        let all = [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse];
        for d in all {
            for sql in [
                "SELECT * FROM t WHERE a = 'DROP TABLE t'",
                "(select 1) union (select 2)",
                "WITH x AS (SELECT 1) SELECT * FROM x",
                "VALUES (1), (2)",
                "EXPLAIN SELECT 1",
                "EXPLAIN DELETE FROM t",
                "BEGIN",
                "begin transaction",
                "COMMIT",
                "END",
                "ROLLBACK TO SAVEPOINT a",
                "SAVEPOINT a",
                "RELEASE a",
                "ANALYZE",
                // The server refuses these without a word to go by.
                "",
                "'text'",
                "-- a comment",
            ] {
                assert_eq!(asks(sql, d), None, "{d:?}: {sql}");
            }
            for sql in
                ["DELETE FROM t", "CREATE TABLE t (a INT)", "CALL p()", "EXECUTE p", "IMPORT DATABASE 'd'"]
            {
                assert_eq!(asks(sql, d), Some(Asks::Writes), "{d:?}: {sql}");
            }
            // One nobody thought of.
            assert_eq!(asks("FROBNICATE t", d), Some(Asks::MayChange), "{d:?}");
        }
        let everyday: [(Dialect, &[&str]); 4] = [
            (
                Dialect::Postgres,
                &[
                    "SHOW work_mem",
                    "SET search_path = shop",
                    "SET LOCAL statement_timeout = 0",
                    "RESET ALL",
                    "TABLE t",
                    "PREPARE p AS DELETE FROM t",
                    "DEALLOCATE p",
                    "DECLARE c CURSOR FOR SELECT 1",
                    "FETCH 10 FROM c",
                    "CLOSE c",
                    "LISTEN a",
                    "LOAD 'auto_explain'",
                    "EXPLAIN ANALYZE SELECT 1",
                    "ANALYZE VERBOSE t",
                    "START TRANSACTION READ ONLY",
                ],
            ),
            (
                Dialect::Mysql,
                &[
                    "SHOW CREATE TABLE t",
                    "USE shop",
                    "DESCRIBE t",
                    "SET NAMES utf8mb4",
                    "SET @a = 1, @global = 2",
                    "SET @password = 'x'",
                    "SET SESSION sql_mode = DEFAULT",
                    "SET @@session.sql_mode = ''",
                    "/*!40101 SET NAMES utf8mb4 */",
                    "SELECT count(*) INTO @n FROM t",
                    "START TRANSACTION",
                    "UNLOCK TABLES",
                    "CHECK TABLE t",
                    "ANALYZE TABLE t",
                    "ANALYZE SELECT * FROM t",
                    "SET STATEMENT max_statement_time=5 FOR SELECT * FROM t",
                ],
            ),
            (
                Dialect::Sqlite,
                &[
                    "PRAGMA table_info(t)",
                    "PRAGMA user_version",
                    "EXPLAIN QUERY PLAN DELETE FROM t",
                    "ATTACH 'b.db' AS b",
                    "DETACH b",
                ],
            ),
            (
                Dialect::Duckdb,
                &[
                    "FROM t",
                    "SUMMARIZE t",
                    "PIVOT t ON a",
                    "DESCRIBE t",
                    "SHOW TABLES",
                    "USE main",
                    "SET TimeZone = 'UTC'",
                    "INSTALL json",
                    "LOAD json",
                    "ATTACH 'b.duckdb'",
                    "PRAGMA database_size",
                    "CHECKPOINT",
                ],
            ),
        ];
        for (d, sql) in everyday.iter().flat_map(|(d, all)| all.iter().map(|sql| (*d, *sql))) {
            assert_eq!(asks(sql, d), None, "{d:?}: {sql}");
        }
        let (may, writes) = (Some(Asks::MayChange), Some(Asks::Writes));
        for (d, sql, why) in [
            (Dialect::Postgres, "SELECT * INTO b FROM a", writes),
            (Dialect::Postgres, "REFRESH MATERIALIZED VIEW a", writes),
            (Dialect::Postgres, "IMPORT FOREIGN SCHEMA a FROM SERVER b INTO c", writes),
            (Dialect::Postgres, "REASSIGN OWNED BY a TO b", writes),
            (Dialect::Postgres, "SECURITY LABEL ON TABLE a IS 'b'", writes),
            (Dialect::Mysql, "SET GLOBAL max_connections = 5", may),
            (Dialect::Mysql, "SET @a = 1, @@GLOBAL.max_connections = 5", may),
            (Dialect::Mysql, "SET PERSIST max_connections = 5", may),
            (Dialect::Mysql, "SET @@persist_only.back_log = 5", may),
            (Dialect::Mysql, "SET PASSWORD = 'x'", may),
            (Dialect::Mysql, "SET DEFAULT ROLE a TO b", may),
            (Dialect::Mysql, "/*!50000 SET GLOBAL max_connections = 5 */", may),
            (Dialect::Mysql, "SET STATEMENT max_statement_time=5 FOR DELETE FROM t", writes),
            (Dialect::Mysql, "SHUTDOWN", may),
            (Dialect::Mysql, "RESTART", may),
            (Dialect::Mysql, "KILL 5", may),
            (Dialect::Mysql, "PURGE BINARY LOGS TO 'a'", may),
            (Dialect::Mysql, "RESET REPLICA", may),
            (Dialect::Mysql, "START REPLICA", may),
            (Dialect::Mysql, "IMPORT TABLE FROM 'a.sdi'", writes),
            (Dialect::Mysql, "INSTALL PLUGIN a SONAME 'a.so'", may),
            (Dialect::Mysql, "OPTIMIZE TABLE t", may),
            (Dialect::Mysql, "REPAIR TABLE t", may),
            (Dialect::Mysql, "FLUSH TABLES WITH READ LOCK", may),
            (Dialect::Mysql, "SELECT * FROM t INTO OUTFILE '/a.csv'", may),
            (Dialect::Mysql, "TABLE t INTO DUMPFILE '/a.csv'", may),
            (Dialect::Sqlite, "PRAGMA user_version = 2", may),
            (Dialect::Sqlite, "PRAGMA wal_checkpoint", may),
            (Dialect::Duckdb, "EXPORT DATABASE 'all'", may),
            (Dialect::Duckdb, "PRAGMA memory_limit = '1GB'", may),
        ] {
            assert_eq!(asks(sql, d), why, "{d:?}: {sql}");
        }
    }

    #[test]
    fn what_may_move_the_search_path_is_asked_about() {
        let both = [Dialect::Postgres, Dialect::Duckdb];
        for dialect in both {
            for sql in [
                "SET search_path TO shop",
                "-- to the shop\nset schema 'shop'",
                "RESET ALL",
                "DISCARD ALL",
                "USE shop",
                "PRAGMA search_path='shop'",
                "SELECT pg_catalog.set_config('search_path', '', false)",
                "CALL go_there()",
                "DO $$ BEGIN PERFORM 1; END $$",
                "EXECUTE going",
                "CREATE SCHEMA shop",
                "DROP SCHEMA IF EXISTS shop CASCADE",
                "ALTER SCHEMA shop RENAME TO store",
            ] {
                assert!(may_move_path(sql, dialect), "{dialect:?}: {sql}");
            }
            for sql in [
                "SELECT * FROM search_path",
                "SELECT 'SET search_path TO shop'",
                "UPDATE t SET schema = 1",
                "CREATE TABLE shop.t (id int)",
                "BEGIN",
                "COMMIT",
                "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE",
                "SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY",
                "SET CONSTRAINTS ALL DEFERRED",
                "",
            ] {
                assert!(!may_move_path(sql, dialect), "{dialect:?}: {sql}");
            }
        }
        for dialect in [Dialect::Mysql, Dialect::Sqlite] {
            assert!(!may_move_path("USE shop", dialect) && !may_move_path("SET search_path = 1", dialect));
        }
    }
}
