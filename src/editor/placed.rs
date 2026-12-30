//! Words that are keywords only where SQL has them: `filter` after `count(*)`, `function` after
//! CREATE. They're coloured and offered there, and anywhere else they're names like any other, as
//! a column called `type` or `language` is. The lexer calls them all names ([`sql::is_keyword`] is
//! for those that count everywhere), so nothing that reads or quotes SQL changes with this list.

use std::collections::HashMap;
use std::sync::LazyLock;

use super::define::{Walk, Wants};
use super::scope::{is, is_any};
use super::sql::{Dialect, Kind, Token};

/// The databases that have a word.
const P: u8 = 1;
const M: u8 = 2;
const S: u8 = 4;
const D: u8 = 8;
const C: u8 = 16;
const ALL: u8 = P | M | S | D | C;
/// Those that keep to standard SQL's tables: ClickHouse's are its own.
const FOUR: u8 = P | M | S | D;

fn bit(dialect: Dialect) -> u8 {
    match dialect {
        Dialect::Postgres => P,
        Dialect::Mysql => M,
        Dialect::Sqlite => S,
        Dialect::Duckdb => D,
        Dialect::Clickhouse => C,
    }
}

/// Where a word is a keyword, by what's before it.
#[derive(Clone, Copy)]
enum After {
    /// First in a statement, or in one inside a routine's body.
    Start,
    /// After one of these: a word, or a few in a row.
    Words(&'static [&'static str]),
    /// What CREATE, ALTER or DROP is of, and what COMMENT ON and GRANT … ON are.
    Object,
    /// Anywhere outside brackets after the name of what's made.
    Body,
    /// After CREATE TABLE's name, or its brackets.
    Options,
    /// First in one of ALTER TABLE's actions.
    Action,
    /// After a column's type.
    Column,
    /// After `alter column x`.
    Change,
    /// After a value, a name or a bracket.
    Value,
    /// Where a value is due.
    Due,
}
use After::{Action, Body, Change, Column, Due, Object, Options, Start, Value, Words};

/// What has to come next for a word already written to be the keyword.
#[derive(Clone, Copy)]
enum Then {
    Anything,
    Words(&'static [&'static str]),
    /// A string or a number.
    Literal,
    /// Those, a name or a bracket.
    Operand,
}

#[derive(Clone, Copy)]
struct Placed {
    word: &'static str,
    dialects: u8,
    after: After,
    /// Only in statements that begin with one of these, or that make one. Any, when empty.
    of: &'static [&'static str],
    then: Then,
}

const fn at(word: &'static str, dialects: u8, after: After) -> Placed {
    Placed { word, dialects, after, of: &[], then: Then::Anything }
}

impl Placed {
    const fn of(self, of: &'static [&'static str]) -> Self {
        Self { of, ..self }
    }

    const fn then(self, words: &'static [&'static str]) -> Self {
        Self { then: Then::Words(words), ..self }
    }

    const fn literal(self) -> Self {
        Self { then: Then::Literal, ..self }
    }

    const fn operand(self) -> Self {
        Self { then: Then::Operand, ..self }
    }

    /// Whether the place alone nearly says the word, so that it's offered over the others.
    fn is_due(&self) -> bool {
        match self.after {
            Start | Value | Due => false,
            // Where a value can be too.
            Words(words) => ![")", "GROUP BY", "="].iter().any(|value| words.contains(value)),
            Object | Body | Options | Action | Column | Change => true,
        }
    }
}

const ROUTINE: &[&str] = &["FUNCTION", "PROCEDURE", "DO"];
const UPSERT: &[&str] = &["INSERT", "WITH"];
/// A window's frame.
const FRAME: &[&str] = &[
    "ROWS",
    "RANGE",
    "GROUPS",
    "ROWS BETWEEN",
    "RANGE BETWEEN",
    "GROUPS BETWEEN",
    "PRECEDING AND",
    "FOLLOWING AND",
    "ROW AND",
];
const FOR_UPDATE: &[&str] = &["FOR UPDATE", "FOR SHARE", "KEY UPDATE", "KEY SHARE"];

const PLACED: &[Placed] = &[
    // ---- What a statement begins with ----
    at("ABORT", P, Start),
    at("ATTACH", S | D | C, Start),
    at("BACKUP", C, Start),
    at("CALL", P | M | D, Start),
    at("CHECKPOINT", P | D, Start),
    at("CLUSTER", P, Start),
    at("COMMENT", P | D, Start),
    at("COPY", P | D, Start),
    at("DEALLOCATE", P | M | D, Start),
    at("DECLARE", P | M, Start),
    at("DETACH", S | D | C, Start),
    at("DISCARD", P, Start),
    at("DO", P | M, Start),
    at("EXCHANGE", C, Start),
    at("EXECUTE", P | M | D, Start),
    at("EXPORT", D, Start),
    at("FLUSH", M, Start),
    at("IMPORT", P | D, Start),
    at("INSTALL", D, Start),
    at("KILL", M | C, Start),
    at("LISTEN", P, Start),
    at("LOAD", P | M | D, Start),
    at("LOCK", P | M, Start),
    at("NOTIFY", P, Start),
    at("OPTIMIZE", M | C, Start),
    at("PIVOT", D, Start),
    at("PRAGMA", S | D, Start),
    at("PREPARE", P | M | D, Start),
    at("REFRESH", P, Start),
    at("REINDEX", P | S, Start),
    at("RELEASE", P | M | S, Start),
    at("RESET", P | M | D, Start),
    at("RESTORE", C, Start),
    at("SAVEPOINT", P | M | S, Start),
    at("START", P | M | D, Start),
    at("SUMMARIZE", D, Start),
    at("SYSTEM", C, Start),
    at("UNDROP", C, Start),
    at("UNLISTEN", P, Start),
    at("UNLOCK", M, Start),
    at("UNPIVOT", D, Start),
    at("VACUUM", P | S | D, Start),
    // In a routine's body.
    at("CLOSE", P | M, Start),
    at("ELSEIF", M, Start),
    at("ITERATE", M, Start),
    at("LEAVE", M, Start),
    at("LOOP", M, Start),
    at("OPEN", M, Start),
    at("REPEAT", M, Start),
    at("RESIGNAL", M, Start),
    at("RETURN", P | M, Start),
    at("SIGNAL", M, Start),
    at("WHILE", M, Start),
    at("LOOP", M, Words(&[":", "END"])),
    at("WHILE", M, Words(&[":", "END"])),
    at("REPEAT", M, Words(&[":", "END"])),
    at("UNTIL", M, Start),
    at("DO", M, Value).of(&["WHILE"]),
    at("EXIT", M, Words(&["DECLARE"])),
    at("CONTINUE", M, Words(&["DECLARE"])),
    at("HANDLER", M, Words(&["EXIT", "CONTINUE"])),
    at("CURSOR", P | M, Value).then(&["FOR", "WITH"]),
    // ---- What's made, changed and dropped ----
    at("FUNCTION", P | M | D | C, Object),
    at("PROCEDURE", P | M, Object),
    at("TRIGGER", P | M | S, Object),
    at("TEMPORARY", ALL, Object),
    at("TEMP", P | S | D, Object),
    at("SEQUENCE", P | M | D, Object),
    at("TYPE", P | D, Object),
    at("EXTENSION", P, Object),
    at("MATERIALIZED", P | C, Object),
    at("DICTIONARY", C, Object),
    at("QUOTA", C, Object),
    at("ROLE", P | M | C, Object),
    at("USER", P | M | C, Object),
    at("DOMAIN", P, Object),
    at("POLICY", P, Object),
    at("EVENT", M, Object),
    at("MACRO", D, Object),
    at("SECRET", D, Object),
    at("VIRTUAL", S, Object),
    at("UNLOGGED", P, Object),
    at("AGGREGATE", P, Object),
    at("OPERATOR", P, Object),
    at("COLLATION", P, Object),
    at("RULE", P, Object),
    at("SERVER", P | M, Object),
    at("PUBLICATION", P, Object),
    at("SUBSCRIPTION", P, Object),
    at("FULLTEXT", M, Object),
    at("SPATIAL", M, Object),
    at("MATERIALIZED", P, Words(&["REFRESH"])),
    at("MATERIALIZED", P | S | D, Words(&["AS", "AS NOT"])).then(&["("]),
    at("CONCURRENTLY", P, Words(&["INDEX", "VIEW"])).of(&["CREATE", "DROP", "REINDEX", "REFRESH"]),
    at("TEMP", P, Words(&["INTO"])).of(&["SELECT", "WITH"]).operand(),
    at("TEMPORARY", P, Words(&["INTO"])).of(&["SELECT", "WITH"]).operand(),
    // ---- Functions, procedures and triggers ----
    at("RETURNS", P | M, Body).of(ROUTINE),
    at("LANGUAGE", P | M, Body).of(ROUTINE),
    at("RETURN", P | M, Body).of(ROUTINE),
    at("IMMUTABLE", P, Body).of(ROUTINE),
    at("STABLE", P, Body).of(ROUTINE),
    at("VOLATILE", P, Body).of(ROUTINE),
    at("STRICT", P, Body).of(ROUTINE),
    at("PARALLEL", P, Body).of(ROUTINE),
    at("COST", P, Body).of(ROUTINE),
    at("SECURITY", P | M, Body).of(ROUTINE),
    at("DEFINER", P | M, Words(&["SECURITY"])),
    at("INVOKER", P | M, Words(&["SECURITY"])),
    at("DETERMINISTIC", M, Body).of(ROUTINE),
    at("READS", M, Body).of(ROUTINE),
    at("MODIFIES", M, Body).of(ROUTINE),
    at("SQL", M, Words(&["READS", "MODIFIES", "CONTAINS", "NO"])),
    at("DATA", M, Words(&["SQL"])),
    at("SETOF", P, Words(&["RETURNS"])),
    at("TRIGGER", P, Words(&["RETURNS"])),
    at("VOID", P, Words(&["RETURNS"])),
    at("BEFORE", P | M | S, Body).of(&["TRIGGER"]),
    at("AFTER", P | M | S, Body).of(&["TRIGGER"]),
    at("INSTEAD", P | S, Body).of(&["TRIGGER"]),
    at("OF", P | S, Words(&["INSTEAD", "UPDATE"])).of(&["TRIGGER"]),
    at("EACH", P | M | S, Words(&["FOR"])).of(&["TRIGGER"]),
    at("ROW", P | M | S, Words(&["EACH"])),
    at("STATEMENT", P, Words(&["EACH"])),
    at("EXECUTE", P, Body).of(&["TRIGGER"]),
    at("FUNCTION", P, Words(&["EXECUTE"])),
    at("PROCEDURE", P, Words(&["EXECUTE"])),
    // ---- Tables ----
    at("GENERATED", FOUR, Column),
    at("ALWAYS", FOUR, Words(&["GENERATED"])),
    at("IDENTITY", P, Words(&["GENERATED ALWAYS AS", "DEFAULT AS"])),
    at("STORED", P | M | S | D, Column),
    at("VIRTUAL", FOUR, Column),
    at("COLLATE", FOUR, Column),
    at("AUTOINCREMENT", S, Column),
    at("AUTO_INCREMENT", M, Column),
    at("UNSIGNED", M, Column),
    at("ZEROFILL", M, Column),
    at("COMMENT", M | C, Column),
    at("CHARACTER", M, Column).then(&["SET"]),
    at("AFTER", M | C, Column).of(&["ALTER"]),
    at("DEFERRABLE", P | S, Column),
    at("INITIALLY", P | S, Column),
    at("DEFERRED", P | S, Words(&["INITIALLY", "BEGIN"])),
    at("IMMEDIATE", P | S, Words(&["INITIALLY", "BEGIN"])),
    at("EXCLUSIVE", S, Words(&["BEGIN"])),
    at("PRECISION", ALL, Words(&["DOUBLE"])),
    at("RESTRICT", FOUR, Words(&["ON DELETE", "ON UPDATE"])),
    at("NO", FOUR, Words(&["ON DELETE", "ON UPDATE"])),
    at("ACTION", FOUR, Words(&["NO"])),
    at("RESTRICT", P | M | D, Value).of(&["DROP"]),
    at("MATERIALIZED", C, Column),
    at("ALIAS", C, Column),
    at("EPHEMERAL", C, Column),
    at("CODEC", C, Column).then(&["("]),
    at("TTL", C, Column),
    at("ENGINE", M | C, Options),
    at("TTL", C, Options),
    at("SETTINGS", C, Options),
    at("SAMPLE", C, Options).then(&["BY"]),
    at("CHARSET", M, Options),
    at("COLLATE", M, Options),
    at("COMMENT", M | C, Options),
    at("AUTO_INCREMENT", M, Options),
    at("WITHOUT", S, Options),
    at("ROWID", S, Words(&["WITHOUT"])),
    at("STRICT", S, Options),
    at("INHERITS", P, Options),
    at("TABLESPACE", P, Options),
    at("TABLESPACE", P, Body).of(&["INDEX"]),
    at("CHARSET", M, Body).of(&["DATABASE"]),
    at("COLLATE", M, Body).of(&["DATABASE"]),
    at("PRESERVE", P, Words(&["COMMIT"])),
    at("RANGE", P | M, Words(&["BY"])).of(&["TABLE"]).then(&["(", "COLUMNS"]),
    at("LIST", P | M, Words(&["BY"])).of(&["TABLE"]).then(&["(", "COLUMNS"]),
    at("HASH", P | M, Words(&["BY"])).of(&["TABLE"]).then(&["("]),
    at("OF", P, Words(&["PARTITION"])),
    at("MODIFY", M | C, Action),
    at("CHANGE", M, Action),
    at("ENGINE", M, Action),
    at("COMMENT", M | C, Action),
    at("AUTO_INCREMENT", M, Action),
    at("OWNER", P, Action),
    at("ENABLE", P, Action),
    at("DISABLE", P, Action),
    at("VALIDATE", P, Action),
    at("ATTACH", P | C, Action).then(&["PARTITION", "PART"]),
    at("DETACH", P | C, Action).then(&["PARTITION", "PART"]),
    at("CLEAR", C, Action).then(&["COLUMN", "INDEX", "PROJECTION"]),
    at("FREEZE", C, Action),
    at("MATERIALIZE", C, Action).then(&["COLUMN", "INDEX", "PROJECTION", "TTL"]),
    at("CLUSTER", C, Words(&["ON"])).of(&["ALTER", "CREATE", "DROP", "OPTIMIZE", "RENAME", "TRUNCATE"]),
    at("ROW", P, Words(&["ENABLE", "DISABLE", "FORCE"])),
    at("TRIGGER", P, Words(&["ENABLE", "DISABLE"])),
    at("LEVEL", P, Words(&["ROW"])),
    at("SECURITY", P, Words(&["LEVEL"])),
    at("TYPE", P | D, Change),
    at("DATA", P | D, Words(&["SET"])).of(&["ALTER"]).then(&["TYPE"]),
    at("TYPE", P | D, Words(&["SET DATA"])),
    at("ENUM", P | D, Words(&["AS"])).of(&["TYPE"]),
    at("INCREMENT", P | M | D, Body).of(&["SEQUENCE"]),
    at("MINVALUE", P | M | D, Body).of(&["SEQUENCE"]),
    at("MAXVALUE", P | M | D, Body).of(&["SEQUENCE"]),
    at("START", P | M | D, Body).of(&["SEQUENCE"]),
    at("RESTART", P | M, Body).of(&["SEQUENCE"]),
    at("CYCLE", P | M | D, Body).of(&["SEQUENCE"]),
    at("CACHE", P | M, Body).of(&["SEQUENCE"]),
    at("OWNED", P, Body).of(&["SEQUENCE"]),
    at("RESTART", P, Value).of(&["TRUNCATE"]),
    at("IDENTITY", P, Words(&["RESTART", "CONTINUE"])),
    at("PASSWORD", P, Body).of(&["ROLE", "USER"]),
    at("LOGIN", P, Body).of(&["ROLE", "USER"]),
    at("IDENTIFIED", M, Body).of(&["USER"]),
    at("PRIVILEGES", P | M, Words(&["ALL"])).of(&["GRANT", "REVOKE"]),
    at("USAGE", P | M, Words(&["GRANT", "REVOKE"])),
    at("EXECUTE", P | M, Words(&["GRANT", "REVOKE"])),
    // ---- Upserts and merges ----
    at("CONFLICT", P | S | D, Words(&["ON"])).of(UPSERT).then(&["(", "DO", "ON", "WHERE"]),
    at("DO", P | S | D, Words(&["CONFLICT", ")"])).of(UPSERT).then(&["NOTHING", "UPDATE"]),
    at("NOTHING", P | S | D, Words(&["DO"])),
    at("DUPLICATE", M, Words(&["ON"])).of(UPSERT).then(&["KEY"]),
    at("IGNORE", S, Words(&["INSERT OR", "UPDATE OR"])),
    at("IGNORE", M, Words(&["INSERT", "UPDATE", "DELETE"])),
    at("MATCHED", P | D, Words(&["WHEN", "WHEN NOT"])).of(&["MERGE", "WITH"]),
    // ---- Queries ----
    at("FILTER", P | S | D | C, Words(&[")"])).then(&["("]),
    at("WITHIN", P | D, Words(&[")"])).then(&["GROUP"]),
    at("INTERVAL", P, Due).literal(),
    at("INTERVAL", M | D | C, Due).operand(),
    at("COLLATE", ALL, Value).operand(),
    at("SEPARATOR", M, Value).literal(),
    // ClickHouse has it since 26.12 or so, and not in 26.3.
    at("ESCAPE", FOUR, Value).literal(),
    at("LAST", P | S | D | C, Words(&["NULLS"])),
    at("FORCE", M, Value).then(&["INDEX", "KEY"]),
    at("SIMILAR", P | D, Value).then(&["TO"]),
    at("SIMILAR", P | D, Words(&["NOT"])).then(&["TO"]),
    at("REGEXP", S | M | C, Value).operand(),
    at("REGEXP", S | M | C, Words(&["NOT"])).operand(),
    at("RLIKE", M, Value).operand(),
    at("GLOB", S | D, Value).operand(),
    at("MATCH", S, Value).operand(),
    at("DIV", M | C, Value).operand(),
    at("XOR", M, Value).operand(),
    at("ANY", P | M | D | C, Words(&["=", ">", "<"])).then(&["("]),
    at("ARRAY", P | D, Due).then(&["["]),
    at("AT", P | D, Value).then(&["TIME"]),
    at("TIME", P | D, Words(&["AT", "WITHOUT", "TIMESTAMP WITH", "TIME WITH", ") WITH"])).then(&["ZONE"]),
    at("ZONE", P | D, Words(&["AT TIME", "WITH TIME", "WITHOUT TIME"])),
    at("WITHOUT", P | D, Words(&["TIMESTAMP", "TIME", ")"])).then(&["TIME"]),
    at("ORDINALITY", P | D, Words(&[") WITH"])),
    at("TABLESAMPLE", P | D, Value).operand(),
    at("QUALIFY", D | C, Value).operand(),
    at("EXCLUDE", D, Words(&["*"])).then(&["("]),
    at("ASOF", D | C, Value).then(&["JOIN", "LEFT"]),
    at("POSITIONAL", D, Value).then(&["JOIN"]),
    at("SEMI", D | C, Value).then(&["JOIN", "LEFT", "RIGHT"]),
    at("ANTI", D | C, Value).then(&["JOIN", "LEFT", "RIGHT"]),
    at("ASOF", C, Words(&["LEFT"])).then(&["JOIN"]),
    at("SEMI", C, Words(&["LEFT", "RIGHT"])).then(&["JOIN"]),
    at("ANTI", C, Words(&["LEFT", "RIGHT"])).then(&["JOIN"]),
    at("ANY", C, Value).then(&["JOIN", "LEFT", "RIGHT", "INNER"]),
    at("ANY", C, Words(&["LEFT", "RIGHT", "INNER"])).then(&["JOIN"]),
    at("PASTE", C, Value).then(&["JOIN"]),
    at("ARRAY", C, Value).then(&["JOIN"]),
    at("ARRAY", C, Words(&["LEFT"])).then(&["JOIN"]),
    at("GLOBAL", C, Value).then(&["IN", "NOT", "JOIN", "LEFT", "RIGHT", "INNER", "ANY"]),
    at("FINAL", C, Value).of(&["SELECT", "WITH", "FROM", "INSERT", "OPTIMIZE"]),
    at("SAMPLE", C, Value).literal(),
    at("PREWHERE", C, Value).operand(),
    at("SETTINGS", C, Value).operand(),
    at("FORMAT", C, Value).operand(),
    at("APPLY", C, Words(&["*", ")"])).then(&["("]),
    at("TOTALS", C, Words(&["WITH"])),
    at("TIES", C, Words(&["WITH"])),
    at("FILL", C, Words(&["WITH"])),
    at("STEP", C, Value).operand(),
    at("DEDUPLICATE", C, Value).of(&["OPTIMIZE"]),
    at("STRAIGHT_JOIN", M, Value).operand(),
    at("ROLLUP", M | C, Words(&["WITH"])).of(&["SELECT"]),
    at("CUBE", C, Words(&["WITH"])).of(&["SELECT"]),
    at("ROLLUP", P | D | C, Words(&["GROUP BY"])).then(&["("]),
    at("CUBE", P | D | C, Words(&["GROUP BY"])).then(&["("]),
    at("GROUPING", P | D | C, Words(&["GROUP BY"])).then(&["SETS"]),
    at("SETS", P | D | C, Words(&["GROUPING"])),
    at("RANGE", ALL, Value).then(&["BETWEEN", "UNBOUNDED", "CURRENT"]),
    at("GROUPS", P | S | D, Value).then(&["BETWEEN", "UNBOUNDED", "CURRENT"]),
    at("UNBOUNDED", ALL, Words(FRAME)).then(&["PRECEDING", "FOLLOWING"]),
    at("PRECEDING", ALL, Words(&["UNBOUNDED"])),
    at("FOLLOWING", ALL, Words(&["UNBOUNDED"])),
    at("PRECEDING", ALL, Value).then(&["AND", ")", "EXCLUDE"]),
    at("FOLLOWING", ALL, Value).then(&["AND", ")", "EXCLUDE"]),
    at("CURRENT", ALL, Words(FRAME)).then(&["ROW"]),
    at("ROW", ALL, Words(&["CURRENT"])),
    at("ROW", P | D, Words(&["FETCH FIRST", "FETCH NEXT"])),
    at("SHARE", P | M, Words(&["FOR", "FOR KEY"])),
    at("SKIP", P | M, Words(FOR_UPDATE)),
    at("LOCKED", P | M, Words(&["SKIP"])),
    at("NOWAIT", P | M, Words(FOR_UPDATE)),
    // ---- Transactions, settings and what a database is asked ----
    at("ISOLATION", P, Words(&["TRANSACTION", "BEGIN"])),
    at("ISOLATION", M, Words(&["SET TRANSACTION", "SESSION TRANSACTION", "GLOBAL TRANSACTION"])),
    at("LEVEL", P | M, Words(&["ISOLATION"])),
    at("READ", P | M, Words(&["LEVEL", "TRANSACTION", "REPEATABLE"])),
    at("REPEATABLE", P | M, Words(&["LEVEL"])),
    at("SERIALIZABLE", P | M, Words(&["LEVEL"])),
    at("COMMITTED", P | M, Words(&["LEVEL READ"])),
    at("UNCOMMITTED", P | M, Words(&["LEVEL READ"])),
    at("WRITE", P | M, Words(&["READ"])),
    at("LOCAL", P | D, Words(&["SET"])).of(&["SET"]).operand(),
    at("SESSION", P | M | D, Words(&["SET"])).of(&["SET"]).operand(),
    at("GLOBAL", M | D, Words(&["SET"])).of(&["SET"]).operand(),
    at("VERBOSE", P, Words(&["EXPLAIN", "ANALYZE", "VACUUM"])),
    at("QUERY", S, Words(&["EXPLAIN"])).then(&["PLAN"]),
    at("PLAN", S, Words(&["QUERY"])),
    at("QUERY", C, Words(&["EXPLAIN"])).then(&["TREE"]),
    at("TREE", C, Words(&["EXPLAIN QUERY"])),
    at("PLAN", C, Words(&["EXPLAIN"])),
    at("PIPELINE", C, Words(&["EXPLAIN"])),
    at("ESTIMATE", C, Words(&["EXPLAIN"])),
    at("SYNTAX", C, Words(&["EXPLAIN"])),
    at("AST", C, Words(&["EXPLAIN"])),
    at("QUERY", C, Words(&["KILL"])),
    at("MUTATION", C, Words(&["KILL"])),
    at("TABLES", M | D | C, Words(&["SHOW", "SHOW FULL"])),
    at("DATABASES", M | D | C, Words(&["SHOW"])),
    at("COLUMNS", M | C, Words(&["SHOW", "SHOW FULL"])),
    at("PROCESSLIST", M | C, Words(&["SHOW", "SHOW FULL"])),
    at("STATUS", M, Words(&["SHOW", "GLOBAL", "TABLE"])).of(&["SHOW"]),
    at("VARIABLES", M, Words(&["SHOW", "GLOBAL"])).of(&["SHOW"]),
    at("WARNINGS", M, Words(&["SHOW"])),
    at("GRANTS", M | C, Words(&["SHOW"])),
    at("DICTIONARIES", C, Words(&["SHOW"])),
    at("FUNCTIONS", C, Words(&["SHOW"])),
    at("SETTINGS", C, Words(&["SHOW"])),
    at("CLUSTERS", C, Words(&["SHOW"])),
];

impl Placed {
    /// Whether the word's a keyword at the place `walk` is at, by what's before it.
    fn stands(&self, walk: &Walk) -> bool {
        let last = walk.before(1);
        // A name comes after these, whatever it's called.
        let named = || {
            walk.is_before(
                1,
                &[".", "AS", "ON", "FROM", "JOIN", "INTO", "TABLE", "COLUMN", "TO", "OF", "SCHEMA"],
            )
        };
        self.dialects & bit(walk.dialect) != 0
            && (self.of.is_empty()
                || walk.first_is(self.of)
                || walk.at >= walk.head.body && walk.object_is(self.of))
            && match self.after {
                Start => walk.at == 0 || walk.is_before(1, &["BEGIN", "THEN", "ELSE", "LOOP"]),
                Words(any) => any.iter().any(|words| {
                    let mut back = words.split(' ').rev().enumerate();
                    back.all(|(i, word)| walk.is_before(i + 1, &[word]))
                }),
                Object => {
                    walk.wants() == Some(Wants::Object)
                        || walk.at == 2 && walk.is_before(1, &["ON"]) && walk.first_is(&["COMMENT"])
                        || walk.is_before(1, &["ON"]) && walk.first_is(&["GRANT", "REVOKE"])
                }
                Body => walk.depth == 0 && walk.at > 0 && walk.at >= walk.head.body && !named(),
                Options => walk.wants() == Some(Wants::Options) && !named(),
                Action => walk.wants() == Some(Wants::Action),
                Column => walk.wants() == Some(Wants::Constraint) && !named(),
                Change => walk.wants() == Some(Wants::Change),
                Value => last.is_some_and(|t| after_a_value(walk.text, t)),
                Due => last.is_none_or(|t| !after_a_value(walk.text, t) || is(walk.text, last, "*")),
            }
    }

    /// Whether `next`, what comes after the word, lets it be the keyword.
    fn goes_with(&self, text: &str, next: Option<&&Token>) -> bool {
        let literal = |t: &&Token| matches!(t.kind, Kind::Str | Kind::Number);
        match self.then {
            Then::Anything => !is(text, next, "."),
            Then::Words(words) => is_any(text, next, words),
            Then::Literal => next.is_some_and(literal),
            Then::Operand => next.is_some_and(|t| {
                literal(t) || matches!(t.kind, Kind::Word | Kind::Quoted) || is(text, Some(t), "(")
            }),
        }
    }
}

/// Whether a value, a name or a bracket ends with `last`, rather than one being due.
fn after_a_value(text: &str, last: &Token) -> bool {
    match last.kind {
        Kind::Word | Kind::Quoted | Kind::Str | Kind::Number => true,
        Kind::Punct => is_any(text, Some(&last), &[")", "]", "*"]),
        Kind::Keyword => is_any(text, Some(&last), &["NULL", "TRUE", "FALSE", "END"]),
        Kind::Comment | Kind::Command | Kind::Delimiter | Kind::Space => false,
    }
}

/// The list by its words, in capitals: colouring looks up every name of a script.
static BY_WORD: LazyLock<HashMap<&str, Vec<Placed>>> = LazyLock::new(|| {
    let mut by_word: HashMap<&str, Vec<Placed>> = HashMap::new();
    for placed in PLACED {
        by_word.entry(placed.word).or_default().push(*placed);
    }
    by_word
});

/// The words that are keywords at the place `walk` is at, and whether each is to be offered over
/// the usual ones.
pub fn keywords_at(walk: &Walk) -> Vec<(&'static str, bool)> {
    let mut found: Vec<(&'static str, bool)> = Vec::new();
    for placed in PLACED.iter().filter(|p| p.stands(walk)) {
        if !found.iter().any(|(word, _)| *word == placed.word) {
            found.push((placed.word, placed.is_due()));
        }
    }
    found
}

/// A script's tokens, with the words that are keywords where they are as [`Kind::Keyword`]: for
/// colouring only.
pub fn with_placed(text: &str, mut tokens: Vec<Token>, dialect: Dialect) -> Vec<Token> {
    let mut found = Vec::new();
    for (_, statement) in super::scope::statements(text, &tokens) {
        let Some(statement) = statement else { continue };
        let (places, words): (Vec<usize>, Vec<&Token>) = statement
            .map(|i| (i, &tokens[i]))
            .filter(|(_, t)| !matches!(t.kind, Kind::Space | Kind::Comment))
            .unzip();
        let mut walk = Walk::new(text, &words, dialect);
        for (i, word) in words.iter().enumerate() {
            let named = || BY_WORD.get(text[word.range.clone()].to_ascii_uppercase().as_str());
            if word.kind == Kind::Word
                && let Some(placed) = named()
                && !walk.is_before(1, &["."])
                && placed.iter().any(|p| p.goes_with(text, words.get(i + 1)) && p.stands(&walk))
            {
                found.push(places[i]);
            }
            walk.step();
        }
    }
    for i in found {
        tokens[i].kind = Kind::Keyword;
    }
    tokens
}

/// Every word in the list, for a test that the lexer's own aren't in it.
#[cfg(test)]
pub fn all() -> impl Iterator<Item = &'static str> {
    PLACED.iter().map(|p| p.word)
}

#[cfg(test)]
mod tests {
    use super::super::sql;
    use super::*;

    const DIALECTS: [Dialect; 5] =
        [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse];

    /// The words that are coloured as keywords here and nowhere else.
    fn coloured(text: &str, dialect: Dialect) -> Vec<&str> {
        let before = sql::script_tokens(text, dialect);
        let after = with_placed(text, before.clone(), dialect);
        let changed = before.iter().zip(&after).filter(|(b, a)| b.kind != a.kind);
        changed.map(|(b, _)| &text[b.range.clone()]).collect()
    }

    #[test]
    fn none_is_a_keyword_everywhere() {
        for word in all() {
            assert!(!sql::is_keyword(word), "{word}");
        }
    }

    #[test]
    fn they_re_coloured_where_they_are_keywords() {
        use Dialect::{Clickhouse, Duckdb, Mysql, Postgres, Sqlite};
        for (text, wanted, dialect) in [
            (
                "create function f(a int) returns int language sql immutable as $$ select 1 $$",
                &["function", "returns", "language", "immutable"][..],
                Postgres,
            ),
            (
                "create trigger t before update of total on orders for each row execute function f()",
                &["trigger", "before", "of", "each", "row", "execute", "function"],
                Postgres,
            ),
            ("create materialized view v as select 1", &["materialized"], Postgres),
            (
                "create temp table t (id int generated always as identity)",
                &["temp", "generated", "always", "identity"],
                Postgres,
            ),
            (
                "select count(*) filter (where total > 1), now() - interval '1 day' from orders",
                &["filter", "interval"],
                Postgres,
            ),
            ("select created at time zone 'utc' from orders", &["at", "time", "zone"], Postgres),
            (
                "select sum(a) over (order by b range between unbounded preceding and current row) from t",
                &["range", "unbounded", "preceding", "current", "row"],
                Postgres,
            ),
            ("insert into t values (1) on conflict (id) do nothing", &["conflict", "do", "nothing"], Sqlite),
            ("insert into t values (1) on duplicate key update a = 1", &["duplicate"], Mysql),
            (
                "CREATE TABLE t (id INT UNSIGNED AUTO_INCREMENT COMMENT 'x') ENGINE=InnoDB",
                &["UNSIGNED", "AUTO_INCREMENT", "COMMENT", "ENGINE"],
                Mysql,
            ),
            (
                "DELIMITER $$\nCREATE PROCEDURE p() BEGIN DECLARE n INT; CALL q(); WHILE n < 3 DO SET n = 1; END WHILE; END$$",
                &["PROCEDURE", "DECLARE", "CALL", "WHILE", "DO", "WHILE"],
                Mysql,
            ),
            (
                "create function f() returns int deterministic return 1",
                &["function", "returns", "deterministic", "return"],
                Mysql,
            ),
            ("select * from t order by a nulls last", &["last"], Postgres),
            ("select now() - interval 1 day", &["interval"], Mysql),
            (
                "create table t (id integer primary key autoincrement) without rowid",
                &["autoincrement", "without", "rowid"],
                Sqlite,
            ),
            ("alter table t alter column type type text", &["type"], Postgres),
            ("select * exclude (a) from t qualify row_number() over () = 1", &["exclude", "qualify"], Duckdb),
            (
                "create table t on cluster c (id UInt64 codec(ZSTD), d Date materialized today() ttl d + 1) \
                 engine = MergeTree order by id ttl d settings index_granularity = 8192",
                &["cluster", "codec", "materialized", "ttl", "engine", "ttl", "settings"],
                Clickhouse,
            ),
            (
                "select a from t final prewhere b = 1 left array join tags where c global in (1) settings x = 1 \
                 format JSON",
                &["final", "prewhere", "array", "global", "settings", "format"],
                Clickhouse,
            ),
            (
                "select a, sum(b) from t left any join u on t.id = u.id group by a with totals order by a with fill step 1",
                &["any", "totals", "fill", "step"],
                Clickhouse,
            ),
            ("explain pipeline select 1", &["pipeline"], Clickhouse),
            ("kill query where query_id = 'x'", &["kill", "query"], Clickhouse),
            ("vacuum orders; savepoint a; call f()", &["vacuum", "savepoint", "call"], Postgres),
            ("comment on function f() is 'x'", &["comment", "function"], Postgres),
        ] {
            assert_eq!(coloured(text, dialect), wanted, "{dialect:?} {text}");
        }
    }

    /// A column called what's a keyword elsewhere is a column.
    #[test]
    fn as_names_they_aren_t() {
        for dialect in DIALECTS {
            for text in [
                "select filter, language, type, comment, role, \"user\", action, row, data from orders",
                "select o.filter, o.interval, o.type from function o where o.language = 'en' and type = 1",
                "create table t (filter text, language text, type text, comment text, data int, at int)",
                "create table temp (range int, before int, after int, engine int)",
                "update orders set filter = 1, type = 2 where conflict = 3 and nothing is null",
                "insert into orders (filter, language, trigger) values (1, 2, 3)",
                "select id as interval, count(*) as filter from orders group by type order by language",
                "alter table orders add type int",
                "alter table orders rename column type to language",
                "alter table orders drop column comment",
                "select * from a join b on a.x = b.x where b.function = a.trigger",
                "with filter as (select 1 as type) select type from filter",
                "create index type on language (comment)",
                "drop table function",
                "select final, sample, format, settings, step, array, global from t",
                "select t.final from t where format = 1 and settings = 2 order by step",
            ] {
                assert_eq!(coloured(text, dialect), Vec::<&str>::new(), "{dialect:?} {text}");
            }
        }
    }
}
