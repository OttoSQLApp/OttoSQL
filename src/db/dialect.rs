//! How each database writes SQL, in one place: names; values and parameters;
//! a value read as text; paging, a read-only transaction and EXPLAIN; the types
//! and index methods it offers; and how its SQL is read (comments, strings,
//! quoted names). What OttoSQL writes is built from these, so a new database
//! fills them in once.
//!
//! Whole statements that one feature writes (an ALTER plan, an upsert, the
//! table dialog's TRUNCATE) stay with that feature, built from these. So do
//! the checks of what a database can or can't do.

use super::browse::{Column, TableRef, is_temporal, is_textual};
use crate::editor::sql::is_keyword;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    Postgres,
    Mysql,
    Sqlite,
    Duckdb,
    Clickhouse,
}

/// How a column's JSON is compared: see [`Dialect::json`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Json {
    /// With what's beside it, as the database compares any two.
    Itself,
    /// PostgreSQL's `json`, which keeps what was written and has no `=`.
    AsWritten,
}

/// How a page is read where it has to be a way of its own: only reading, or in the order its rows
/// are stored in ([`Dialect::as_stored`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Reading {
    /// How its transaction starts, which can only read, as [`Dialect::begin_read_only`]'s, with
    /// the settings below made in it. Nothing on ClickHouse, which has none.
    pub begin: &'static str,
    /// What's set for that page alone, each with its value.
    pub settings: &'static [(&'static str, &'static str)],
}

/// PostgreSQL's [`Reading`], both ways from one list.
macro_rules! as_stored {
    ($($name:literal = $value:literal),+) => {
        Reading {
            begin: concat!("BEGIN READ ONLY", $("; SET LOCAL ", $name, " = ", $value),+),
            settings: &[$(($name, $value)),+],
        }
    };
}

/// Whether some text in `json` is what a date, a time or bytes of MySQL's show as in its JSON:
/// `"2026-12-27"`, `"10:00:00.000000"`, `"base64:type15:…"`. More that starts so is no matter.
fn shows_a_time_or_bytes(json: &str) -> bool {
    json.split('"').any(|part| {
        let number = part.strip_prefix('-').unwrap_or(part);
        let digits = number.find(|c: char| !c.is_ascii_digit()).unwrap_or(number.len());
        match number[digits..].chars().next() {
            Some('-') => digits == 4,
            Some(':') => (2..=3).contains(&digits),
            _ => part.starts_with("base64:type"),
        }
    })
}

/// The words DuckDB keeps for itself that aren't among the editor's keywords, so a name
/// that's one has to be quoted (its `duckdb_keywords()`, 2.0.1).
const DUCKDB_RESERVED: &[&str] = &[
    "analyse",
    "anti",
    "any",
    "array",
    "asof",
    "asymmetric",
    "at",
    "authorization",
    "binary",
    "both",
    "by",
    "collate",
    "collation",
    "concurrently",
    "deferrable",
    "do",
    "freeze",
    "generated",
    "glob",
    "initially",
    "isnull",
    "lambda",
    "leading",
    "map",
    "notnull",
    "only",
    "outer",
    "overlaps",
    "pivot",
    "pivot_longer",
    "pivot_wider",
    "placing",
    "positional",
    "qualify",
    "semi",
    "show",
    "similar",
    "some",
    "struct",
    "summarize",
    "symmetric",
    "tablesample",
    "to",
    "trailing",
    "try_cast",
    "tuple",
    "unpack",
    "unpivot",
    "using",
    "variadic",
    "verbose",
    "window",
];

/// The words ClickHouse can't be given as a bare name or alias that aren't among the editor's
/// keywords. A test asks the server about each of its own words.
#[rustfmt::skip]
const CLICKHOUSE_RESERVED: &[&str] = &[
    "anti", "any", "array", "asof", "div", "final", "format", "global", "inf", "infinity", "mod", "nan",
    "parallel", "paste", "prewhere", "qualify", "regexp", "sample", "semi", "settings", "shuffle", "similar",
    "stream", "top",
];

/// What a new table's column holds, for the type it's given.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holds {
    /// Text of any length, or nothing yet.
    Text,
    /// Text of up to 255 characters.
    ShortText,
    Integer,
    BigInteger,
    /// Whole numbers past 64 bits.
    HugeInteger(Digits),
    /// Numbers, some with a fraction.
    Decimal(Digits),
    Boolean,
    Date,
    Timestamp,
    /// A timestamp with its offset from UTC.
    ZonedTimestamp,
    Json,
    Uuid,
}

/// What a column's numbers need, for a type that keeps every digit of each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Digits {
    /// The most of them before the point and after it, with `1e-7` counted as 0.0000001.
    pub before: usize,
    pub after: usize,
    /// Some are written with an exponent.
    pub exponent: bool,
    /// A number of eight bytes, a DOUBLE, is each of them.
    pub double: bool,
    /// Each is either that or a whole number of 64 bits.
    pub double_or_integer: bool,
    /// The most characters one is written in.
    pub longest: usize,
}

impl Digits {
    /// Whether a DECIMAL of up to `most` digits, `scale` of them after the point, has room.
    fn fit(&self, most: usize, scale: usize) -> bool {
        self.after <= scale && self.before.saturating_add(self.after) <= most
    }

    /// The DECIMAL with just enough of them, as `d` spells it.
    fn decimal(&self, d: Dialect) -> String {
        let (digits, scale) = ((self.before + self.after).max(1), self.after);
        match d {
            Dialect::Clickhouse => format!("Decimal({digits}, {scale})"),
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => {
                format!("DECIMAL({digits},{scale})")
            }
        }
    }
}

impl Holds {
    /// Text of up to `longest` characters.
    pub fn text(longest: usize) -> Holds {
        if longest <= 255 { Holds::ShortText } else { Holds::Text }
    }
}

/// The most digits a DECIMAL of DuckDB's has, and a HUGEINT always holds.
const DUCKDB_DIGITS: usize = 38;
/// The most a DECIMAL of MySQL's has, and of those after the point. MariaDB takes more there.
const MYSQL_DIGITS: (usize, usize) = (65, 30);
/// The most a Decimal of ClickHouse's has, and an Int256 always holds.
const CLICKHOUSE_DIGITS: usize = 76;

/// A type of ClickHouse's without what's round it: `LowCardinality(Nullable(String))` is a
/// `String`, and so is `SimpleAggregateFunction(anyLast, String)`. No other database has a type
/// that's written so, and theirs come back as they are.
pub(crate) fn unwrapped(type_name: &str) -> &str {
    let t = type_name.trim();
    let inside = |name: &str| t.strip_prefix(name)?.strip_prefix('(')?.strip_suffix(')');
    if let Some(inner) = inside("Nullable").or_else(|| inside("LowCardinality")) {
        return unwrapped(inner);
    }
    match inside("SimpleAggregateFunction").and_then(|i| i.split_once(", ")) {
        Some((_, inner)) => unwrapped(inner),
        None => t,
    }
}

impl Dialect {
    // ---- Names ----

    /// A name quoted, its own quote marks doubled.
    pub fn quote(self, name: &str) -> String {
        match self {
            Dialect::Mysql => format!("`{}`", name.replace('`', "``")),
            // A backslash escapes what's after it in a name too.
            Dialect::Clickhouse => format!("`{}`", name.replace('\\', "\\\\").replace('`', "``")),
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb => {
                format!("\"{}\"", name.replace('"', "\"\""))
            }
        }
    }

    /// A table's name, with its schema where the database has them.
    pub fn qualified(self, table: &TableRef) -> String {
        self.in_schema(table.schema.as_deref(), &table.name)
    }

    /// `name` in `schema`, quoted; SQLite has no schemas to name.
    pub fn in_schema(self, schema: Option<&str>, name: &str) -> String {
        match (self, schema) {
            (Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse, Some(schema)) => {
                format!("{}.{}", self.quote(schema), self.quote(name))
            }
            (Dialect::Sqlite, _) | (_, None) => self.quote(name),
        }
    }

    /// The schema a name without one is looked for in, and a new table goes to: not named
    /// in a list or a query. MySQL's and ClickHouse's is the database that's open, and SQLite has
    /// none.
    pub fn home_schema(self) -> Option<&'static str> {
        match self {
            Dialect::Postgres => Some("public"),
            Dialect::Duckdb => Some("main"),
            Dialect::Mysql | Dialect::Sqlite | Dialect::Clickhouse => None,
        }
    }

    /// A name bare where it can be: a plain word that isn't a keyword, in
    /// lower case where the database folds bare names. Quoted otherwise.
    pub fn identifier(self, name: &str) -> String {
        let plain = name.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_alphanumeric() || c == '_')
            && !self.reserves(name)
            && (self != Dialect::Clickhouse || name.is_ascii())
            && (!self.folds_bare_names() || !name.chars().any(char::is_uppercase));
        if plain { name.to_owned() } else { self.quote(name) }
    }

    /// A word that can't be a bare name or alias: one of the editor's keywords, or on
    /// DuckDB and ClickHouse another it keeps for itself.
    pub fn reserves(self, word: &str) -> bool {
        let its_own: &[&str] = match self {
            Dialect::Duckdb => DUCKDB_RESERVED,
            Dialect::Clickhouse => CLICKHOUSE_RESERVED,
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => &[],
        };
        is_keyword(word) || its_own.iter().any(|w| w.eq_ignore_ascii_case(word))
    }

    /// Whether bare names are folded to lower case, so a name with capitals
    /// has to be quoted (PostgreSQL).
    pub fn folds_bare_names(self) -> bool {
        match self {
            Dialect::Postgres => true,
            Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    // ---- Values ----

    /// Text as a quoted literal: its quotes doubled, and on MySQL and ClickHouse, which
    /// read a backslash as an escape, its backslashes too. DuckDB takes no SQL past a NUL,
    /// wherever it is, so there one's put together with the text round it; nor does SQLite,
    /// where it's all written as bytes.
    pub fn text_literal(self, text: &str) -> String {
        let quoted = text.replace('\'', "''");
        match self {
            Dialect::Duckdb if text.contains('\0') => {
                format!("('{}')", quoted.replace('\0', "' || chr(0) || '"))
            }
            Dialect::Sqlite if text.contains('\0') => {
                format!("CAST(X'{}' AS TEXT)", super::bytes::hex(text.as_bytes()))
            }
            _ if self.backslash_escapes() => format!("'{}'", quoted.replace('\\', "\\\\")),
            _ => format!("'{quoted}'"),
        }
    }

    /// A number, as it's written beside a single-precision column, which it's compared with:
    /// 0.1 alone is a double there, and no single-precision number is the same as that one. In
    /// quotes PostgreSQL and DuckDB read it as the column's type. MySQL compares its `FLOAT` as a
    /// double whatever it's beside, so there it's made one first, if `casts`
    /// ([`super::can::Can::float_casts`]), and else written as the double that is. So it is for
    /// ClickHouse, whose 26.3 reads one in quotes a step off, `'1.18'` for one.
    pub fn beside_single(self, number: &str, casts: bool) -> String {
        match self {
            Dialect::Postgres | Dialect::Duckdb => return self.text_literal(number),
            Dialect::Sqlite => return number.to_owned(),
            Dialect::Mysql | Dialect::Clickhouse => {}
        }
        let (Ok(double), Ok(single)) = (number.parse::<f64>(), number.parse::<f32>()) else {
            return self.text_literal(number);
        };
        // The largest is shown as a little more than it is, which MySQL's cast refuses.
        let too_large = match self {
            Dialect::Clickhouse => single.is_infinite(),
            _ => double.abs() > f64::from(f32::MAX),
        };
        // It's one already, as 12.5 is, or too large to be one.
        if f64::from(single) == double || too_large {
            return number.to_owned();
        }
        // The cast makes it a double and then a single, which for 7.038531e-26 is the one
        // next to it.
        if casts && double as f32 == single {
            format!("CAST({number} AS FLOAT)")
        } else {
            format!("{:?}", f64::from(single))
        }
    }

    /// Whether a column holds single-precision numbers, which are compared by
    /// [`Self::beside_single`]. MySQL's `FLOAT(10,2)` and `FLOAT UNSIGNED` do too.
    pub fn is_single(self, c: &Column) -> bool {
        let type_name = c.type_name.trim().to_ascii_lowercase();
        match self {
            Dialect::Postgres | Dialect::Duckdb => matches!(type_name.as_str(), "real" | "float"),
            Dialect::Mysql => type_name.starts_with("float"),
            // Its REAL is a double.
            Dialect::Sqlite => false,
            Dialect::Clickhouse => matches!(unwrapped(&c.type_name), "Float32" | "BFloat16"),
        }
    }

    /// How a column's JSON is compared, where it holds that. To MariaDB, and so here, its JSON is
    /// text.
    pub fn json(self, c: &Column) -> Option<Json> {
        let type_name = unwrapped(c.type_name.trim()).to_ascii_lowercase();
        match (self, type_name.as_str()) {
            (Dialect::Postgres, "json") => Some(Json::AsWritten),
            (Dialect::Postgres, "jsonb") => Some(Json::Itself),
            (Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb, "json") => Some(Json::Itself),
            // `JSON(max_dynamic_paths=8, a UInt8)`, too.
            (Dialect::Clickhouse, t) if t == "json" || t.starts_with("json(") => Some(Json::Itself),
            _ => None,
        }
    }

    /// Both sides of a comparison of the JSON in the column `name` with `value`. PostgreSQL reads
    /// text beside its `jsonb` as JSON, and `json` is made that to be compared at all. To MySQL
    /// text is a value of another kind, the same as no object or number, so it's made JSON, if it
    /// is that: a word that isn't, `new`, is the same as the JSON text `"new"`. ClickHouse
    /// compares its JSON with other JSON alone.
    pub fn beside_json(self, json: Json, name: &str, value: &str) -> (String, String) {
        let text = self.text_literal(value);
        let name = name.to_owned();
        match self {
            Dialect::Postgres if json == Json::AsWritten => (format!("{name}::jsonb"), text),
            Dialect::Mysql if serde_json::from_str::<serde::de::IgnoredAny>(value).is_ok() => {
                let value = format!("CAST({text} AS JSON)");
                // MySQL's JSON can hold a time or bytes of its own, from JSON_OBJECT of a column of
                // them. They only show as text, and aren't the same as it until they're made it.
                let name = if shows_a_time_or_bytes(value.as_str()) {
                    format!("CAST(CAST({name} AS CHAR) AS JSON)")
                } else {
                    name
                };
                (name, value)
            }
            Dialect::Clickhouse if serde_json::from_str::<serde::de::IgnoredAny>(value).is_ok() => {
                (name, format!("CAST({text} AS JSON)"))
            }
            // Which it isn't, whatever the column has.
            Dialect::Clickhouse => (self.as_text(&name), text),
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => (name, text),
        }
    }

    /// The JSON in the column `name` as the text it shows as, to look through with
    /// [`Self::like_any_case`]. MySQL would tell its capitals apart otherwise.
    pub fn json_text(self, name: &str) -> String {
        match self {
            Dialect::Postgres => format!("{name}::text"),
            Dialect::Mysql => format!("CAST({name} AS CHAR)"),
            Dialect::Sqlite | Dialect::Duckdb => name.to_owned(),
            Dialect::Clickhouse => self.as_text(name),
        }
    }

    /// Whether a column keeps each value as what it's written as, and finds it as that alone: 5
    /// isn't '5' there. SQLite's do that are declared with no type, as `BLOB`, or `ANY` in a
    /// strict table; and so does what a view works out, which has no type. The words in any
    /// other's type make a number of text or text of a number.
    pub fn keeps_as_written(self, c: &Column) -> bool {
        match self {
            Dialect::Sqlite => {}
            Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => return false,
        }
        let t = c.type_name.trim().to_ascii_lowercase();
        // The words SQLite looks for before BLOB.
        let converts = ["int", "char", "clob", "text"].iter().any(|word| t.contains(word));
        t.is_empty() || t == "any" || (t.contains("blob") && !converts)
    }

    /// Whether text that's a number can be written without quotes. `NaN` and `Infinity`
    /// can't, as they'd be read as names; nor can one longer than the 38 digits DuckDB
    /// keeps of a bare number with a point. ClickHouse makes a double of one with a point, and of
    /// a whole one past 64 bits. In quotes each is read by its column's type.
    pub fn bare_number(self, text: &str) -> bool {
        if self == Dialect::Clickhouse && text.contains(['.', 'e', 'E']) {
            return false;
        }
        let digits = text.bytes().filter(u8::is_ascii_digit).count();
        let most = match self {
            Dialect::Duckdb => 38,
            Dialect::Clickhouse => 18,
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => usize::MAX,
        };
        text.parse::<f64>().is_ok() && (1..=most).contains(&digits)
    }

    /// Whether a column holds doubles that aren't compared with a number written like any other,
    /// but with one of [`Self::beside_double`]: ClickHouse's do.
    pub fn is_double(self, c: &Column) -> bool {
        self == Dialect::Clickhouse && unwrapped(&c.type_name) == "Float64"
    }

    /// A number as it's written beside a double of ClickHouse's: bare, as one with a point is a
    /// double there, and 26.3 reads `'1.14'` in quotes as the double next to it. A whole one says
    /// it's a double once it's long, as it's compared to its last digit otherwise, and a double is
    /// shown with fewer. `None` for what's no number, or infinite.
    pub fn beside_double(self, number: &str) -> Option<String> {
        let finite = number.parse::<f64>().is_ok_and(f64::is_finite);
        if !finite || !number.bytes().any(|b| b.is_ascii_digit()) {
            return None;
        }
        let whole = !number.contains(['.', 'e', 'E']);
        Some(if whole && !self.bare_number(number) { format!("{number}.0") } else { number.to_owned() })
    }

    /// Bytes, given as hex digits, as a literal the database reads as bytes;
    /// `None` where it has none, so they go in as text (PostgreSQL's `\x…`).
    pub fn bytes_literal(self, hex: &str) -> Option<String> {
        match self {
            Dialect::Postgres => None,
            // A bare `0x` would be a name.
            Dialect::Mysql if hex.is_empty() => Some("''".to_owned()),
            Dialect::Mysql => Some(format!("0x{hex}")),
            Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => Some(format!("X'{hex}'")),
        }
    }

    /// Bytes written `0x` and hex, as exports have them and MySQL's cells, as the literal that's
    /// those bytes; `0x` alone is a value of no bytes. `None` for anything else and where they
    /// aren't written so: PostgreSQL's `\x…` goes in as text, and so does what DuckDB shows,
    /// where `0x00FF` is six letters, and ClickHouse, which has no type for bytes. For a cell's, see [`Self::cell_bytes_literal`].
    pub fn shown_bytes_literal(self, shown: &str) -> Option<String> {
        let digits = shown.strip_prefix("0x")?;
        if !digits.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        // Bytes come in pairs of digits, but MySQL shows a BIT in as few as it takes: 5 is `0x5`.
        let pairs = digits.len().is_multiple_of(2);
        match self {
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => None,
            Dialect::Mysql if !pairs => self.bytes_literal(&format!("0{digits}")),
            Dialect::Sqlite if !pairs => None,
            Dialect::Mysql | Dialect::Sqlite => self.bytes_literal(digits),
        }
    }

    /// The `n`th bound parameter, counted from 1. PostgreSQL's and
    /// DuckDB's take a cast to the column's type, as text is bound; MySQL and SQLite read `?`
    /// in order. ClickHouse's says what it is itself: text, or without a cast a whole number, as
    /// a page's LIMIT and OFFSET are.
    pub fn parameter(self, n: usize, cast: Option<&str>) -> String {
        match (self, cast) {
            (Dialect::Postgres | Dialect::Duckdb, Some(type_name)) => format!("CAST(${n} AS {type_name})"),
            (Dialect::Postgres | Dialect::Duckdb, None) => format!("${n}"),
            (Dialect::Mysql | Dialect::Sqlite, _) => "?".to_owned(),
            (Dialect::Clickhouse, Some(type_name)) => format!("CAST({{p{n}:String}} AS {type_name})"),
            (Dialect::Clickhouse, None) => format!("{{p{n}:UInt64}}"),
        }
    }

    // ---- Values read as text ----

    /// An expression's value as text.
    pub fn as_text(self, expr: &str) -> String {
        match self {
            Dialect::Postgres => format!("{expr}::text"),
            Dialect::Mysql => format!("CAST({expr} AS CHAR CHARACTER SET utf8mb4)"),
            Dialect::Sqlite => format!("CAST({expr} AS TEXT)"),
            Dialect::Duckdb => format!("CAST({expr} AS VARCHAR)"),
            Dialect::Clickhouse => format!("toString({expr})"),
        }
    }

    /// The first `n` characters of text.
    pub fn text_prefix(self, text: &str, n: usize) -> String {
        match self {
            Dialect::Postgres | Dialect::Duckdb => format!("left({text}, {n})"),
            Dialect::Mysql => format!("LEFT({text}, {n})"),
            Dialect::Sqlite => format!("substr({text}, 1, {n})"),
            Dialect::Clickhouse => format!("leftUTF8({text}, {n})"),
        }
    }

    /// Text's length in characters, as a 64-bit integer.
    pub fn text_length(self, text: &str) -> String {
        match self {
            // char_length is an int4.
            Dialect::Postgres => format!("char_length({text})::int8"),
            Dialect::Mysql => format!("CHAR_LENGTH({text})"),
            Dialect::Sqlite | Dialect::Duckdb => format!("length({text})"),
            Dialect::Clickhouse => format!("lengthUTF8({text})"),
        }
    }

    /// A column's value whole as text; binary as `0x` and hex, and MariaDB's
    /// vectors by VEC_ToText, the only way they read as text. SQLite's as it is, since its
    /// column doesn't say what that is: see [`super::stored`].
    pub fn column_text(self, c: &Column) -> String {
        let q = self.quote(&c.name);
        match self {
            Dialect::Mysql if c.binary => format!("CONCAT('0x', HEX({q}))"),
            Dialect::Mysql if c.vector => format!("VEC_ToText({q})"),
            Dialect::Sqlite => q,
            Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => self.as_text(&q),
        }
    }

    /// A column's value as a cell shows it, cut to about `n` characters.
    pub fn column_preview(self, c: &Column, n: usize) -> String {
        let q = self.quote(&c.name);
        match self {
            Dialect::Mysql if c.binary => format!("CONCAT('0x', LEFT(HEX({q}), {n}))"),
            Dialect::Mysql if c.vector => self.text_prefix(&format!("VEC_ToText({q})"), n),
            // Numbers as they are, as their text can be of another: see [`super::stored::Said`].
            Dialect::Sqlite => format!(
                "CASE typeof({q}) WHEN 'blob' THEN {} WHEN 'text' THEN {} ELSE {q} END",
                self.blob_prefix(&q, n),
                text_start(&q, n)
            ),
            Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => {
                self.text_prefix(&self.as_text(&q), n)
            }
        }
    }

    /// A key's value, to find its row by: as text, and SQLite's as it is. See
    /// [`super::browse::KeyPart`].
    pub fn key_value(self, name: &str) -> String {
        let q = self.quote(name);
        match self {
            Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => self.as_text(&q),
            Dialect::Sqlite => q,
        }
    }

    // ---- Parts of statements ----

    /// Rows from `offset` on, with no limit: MySQL and SQLite take an OFFSET
    /// only after a LIMIT.
    pub fn offset_without_limit(self, offset: u64) -> String {
        match self {
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => format!("OFFSET {offset}"),
            Dialect::Mysql => format!("LIMIT 18446744073709551615 OFFSET {offset}"),
            Dialect::Sqlite => format!("LIMIT -1 OFFSET {offset}"),
        }
    }

    /// How a transaction that can only read starts. A function in a filter
    /// can switch off the connection's read-only default for what's next,
    /// but not this.
    pub fn begin_read_only(self) -> &'static str {
        match self {
            Dialect::Postgres => "BEGIN READ ONLY",
            Dialect::Mysql => "START TRANSACTION READ ONLY",
            // Opened read-only, which can't be switched off.
            Dialect::Sqlite => "BEGIN",
            Dialect::Duckdb => "BEGIN TRANSACTION READ ONLY",
            // It has none: each question says by itself that it only reads.
            Dialect::Clickhouse => "",
        }
    }

    /// How a page is read in the order its table's rows are stored in, for a table without a key
    /// and no sort, where the server has ways of its own that give another order, or another for
    /// each page. `stored` is whether it's a table's own rows, not what a view makes of them.
    pub(super) fn as_stored(self, stored: bool) -> Option<Reading> {
        match self {
            // From where another read of it has got to, by many at once, or as an index has them.
            Dialect::Postgres if stored => Some(as_stored!(
                "synchronize_seqscans" = "off",
                "max_parallel_workers_per_gather" = "0",
                "enable_indexscan" = "off"
            )),
            // An index may be how a view finds anything at all. And many at once add up a big table
            // in a third of the time, handing over few rows, where those that read it for its own
            // hand over many: at ten times the price for each, only the first still pays.
            Dialect::Postgres => {
                Some(as_stored!("synchronize_seqscans" = "off", "parallel_tuple_cost" = "1"))
            }
            // Many at once hand over what each has got to: the same page of a view was other rows
            // every time. One at a time took no longer (29 Dec 2026).
            Dialect::Clickhouse => Some(Reading { begin: "", settings: &[("max_threads", "1")] }),
            // MySQL and MariaDB are told in the SELECT.
            Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => None,
        }
    }

    /// After a table's name, what has a filter read it in that order too. MariaDB finds the rows
    /// of the first pages by an index, and of those further on without it.
    pub(super) fn without_indexes(self) -> Option<&'static str> {
        match self {
            Dialect::Mysql => Some(" USE INDEX ()"),
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => None,
        }
    }

    /// The most rows to have it sort [`Self::by_all`], or read [`Self::without_indexes`], where
    /// that takes much longer than what it would do: MySQL took 1.3 s to sort 500,000, not 0.2.
    pub(super) fn most_by_all(self) -> Option<u64> {
        match self {
            Dialect::Mysql => Some(500_000),
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => None,
        }
    }

    /// What orders the rows of `from` by all they hold, for those nothing else tells apart. Only
    /// rows that are the same in every column tie: not `a` and `A`, which are one to many a
    /// text column's own order.
    pub(super) fn by_all(self, from: &str, columns: &[Column]) -> Vec<String> {
        // Some of its types have no order: json, xml and point.
        if self == Dialect::Postgres {
            return vec![format!("ROW({from}.*)::text COLLATE \"C\"")];
        }
        let exactly = |c: &Column| {
            let q = format!("{from}.{}", self.quote(&c.name));
            let plain = c.numeric || is_temporal(&c.type_name);
            match self {
                Dialect::Mysql if plain || c.binary => q,
                Dialect::Mysql if c.vector => format!("CAST(VEC_ToText({q}) AS BINARY)"),
                Dialect::Mysql => format!("CAST({q} AS BINARY)"),
                Dialect::Sqlite => format!("{q} COLLATE BINARY"),
                Dialect::Duckdb if is_textual(&c.type_name) => format!("encode({q})"),
                // Its text is in the order of its bytes, and some of what's left has no order:
                // Variant, Dynamic, and what an aggregate has so far.
                Dialect::Clickhouse if !plain && !is_textual(&c.type_name) => self.as_text(&q),
                Dialect::Clickhouse => q,
                Dialect::Postgres | Dialect::Duckdb => q,
            }
        };
        columns.iter().map(exactly).collect()
    }

    /// EXPLAIN for one statement. PostgreSQL's and DuckDB's parenthesised
    /// options can't be followed by ANALYZE, nor ClickHouse's PLAN, so the statement can't turn
    /// it into a real run. ClickHouse's says how much of each table is read, and which index
    /// leaves the rest out, only when it's asked for them.
    pub fn explain(self, statement: &str) -> String {
        match self {
            Dialect::Postgres | Dialect::Duckdb => format!("EXPLAIN (FORMAT TEXT) {statement}"),
            Dialect::Mysql => format!("EXPLAIN {statement}"),
            Dialect::Sqlite => format!("EXPLAIN QUERY PLAN {statement}"),
            Dialect::Clickhouse => format!("EXPLAIN PLAN indexes = 1 {statement}"),
        }
    }

    /// What's said when no row has the key one was read with. ClickHouse finds a row by where it's
    /// kept, which changes when the server puts pieces of a table together.
    pub fn row_not_there(self) -> &'static str {
        match self {
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => {
                "The row is gone; reload the table."
            }
            Dialect::Clickhouse => "The server has moved this row, or it's gone; reload the table.",
        }
    }

    /// Whether a plan can be had for an INSERT, an UPDATE or a DELETE too.
    pub fn explains_changes(self) -> bool {
        match self {
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => true,
            Dialect::Clickhouse => false,
        }
    }

    /// LIKE that ignores case: MySQL's and SQLite's LIKE does already.
    pub fn like_any_case(self) -> &'static str {
        match self {
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => "ILIKE",
            Dialect::Mysql | Dialect::Sqlite => "LIKE",
        }
    }

    /// Whether a value that doesn't fit its column is changed until it does, and nothing said:
    /// 300 in one of a byte is 44 there. The others refuse it.
    pub fn changes_what_doesnt_fit(self) -> bool {
        match self {
            Dialect::Clickhouse => true,
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => false,
        }
    }

    /// Whether a column that takes no NULL and has no default can be left out of a row: it has
    /// 0, no text or whatever its type starts at.
    pub fn fills_what_s_left_out(self) -> bool {
        match self {
            Dialect::Clickhouse => true,
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => false,
        }
    }

    /// A new table's first column, numbered by the database as rows go in; and what's to be
    /// run before its CREATE TABLE. DuckDB numbers nothing itself: a sequence is made, which is
    /// the column's default, named after the table as PostgreSQL names its own. `sequences`:
    /// those there already, as one outlives the table it was made for.
    pub fn identity_column(self, name: &str, table: &str, sequences: &[String]) -> (Option<String>, String) {
        let q = self.quote(name);
        match self {
            Dialect::Postgres => (None, format!("{q} bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY")),
            Dialect::Mysql => (None, format!("{q} BIGINT AUTO_INCREMENT PRIMARY KEY")),
            Dialect::Sqlite => (None, format!("{q} INTEGER PRIMARY KEY")),
            // Nothing numbers rows there.
            Dialect::Clickhouse => (None, format!("{q} UInt64")),
            Dialect::Duckdb => {
                let named = |n: usize| match n {
                    0 => format!("{table}_{name}_seq"),
                    n => format!("{table}_{name}_seq{n}"),
                };
                let taken = |s: &String| sequences.iter().any(|t| t.to_lowercase() == s.to_lowercase());
                let sequence = self.quote(&(0..).map(named).find(|s| !taken(s)).unwrap_or_default());
                let next = self.text_literal(&sequence);
                (
                    Some(format!("CREATE SEQUENCE {sequence}")),
                    format!("{q} BIGINT PRIMARY KEY DEFAULT nextval({next})"),
                )
            }
        }
    }

    // ---- Types and index methods ----

    /// A type as headers and lists show it. PostgreSQL's long standard names
    /// take its own short ones, as its driver and `pg_type` name them
    /// (`timestamptz(3)`, `varchar(255)`, `int4`, `float8`), which say what's
    /// stored; so do DuckDB's times with a zone. MySQL's are short already, as ClickHouse's
    /// are but for its enums, and SQLite's are shown as declared.
    pub fn type_label(self, type_name: &str) -> String {
        match self {
            Dialect::Postgres => {}
            Dialect::Duckdb => {
                return short_enums(type_name)
                    .replace("TIMESTAMP WITH TIME ZONE", "TIMESTAMPTZ")
                    .replace("TIME WITH TIME ZONE", "TIMETZ");
            }
            Dialect::Clickhouse => return short_enums(type_name),
            Dialect::Mysql | Dialect::Sqlite => return type_name.to_owned(),
        }
        let base = type_name.trim_end_matches("[]");
        let arrays = &type_name[base.len()..];
        // `name(n)…` with nothing or a length after `name`, as `(n)…`.
        let after =
            |name: &str| base.strip_prefix(name).filter(|rest| rest.is_empty() || rest.starts_with('('));
        let short = match base {
            "smallint" => "int2".to_owned(),
            "integer" => "int4".to_owned(),
            "bigint" => "int8".to_owned(),
            "real" => "float4".to_owned(),
            "double precision" => "float8".to_owned(),
            "boolean" => "bool".to_owned(),
            "bpchar" => "char".to_owned(),
            _ => {
                if let Some(zoned) = base.strip_suffix(" with time zone") {
                    let (name, precision) = zoned.split_at(zoned.find('(').unwrap_or(zoned.len()));
                    format!("{name}tz{precision}")
                } else if let Some(plain) = base.strip_suffix(" without time zone") {
                    plain.to_owned()
                } else if let Some(length) = after("character varying") {
                    format!("varchar{length}")
                } else if let Some(length) = after("bit varying") {
                    format!("varbit{length}")
                } else if let Some(length) = after("character") {
                    format!("char{length}")
                } else {
                    base.to_owned()
                }
            }
        };
        short + arrays
    }

    /// Common types, offered while a column's type is typed in Structure, the
    /// first for a new column; any other the database knows can be typed in full.
    pub fn column_types(self) -> &'static [&'static str] {
        match self {
            Dialect::Postgres => &[
                "text",
                "varchar(255)",
                "char(2)",
                "int4",
                "int8",
                "int2",
                "numeric(12,2)",
                "float4",
                "float8",
                "bool",
                "date",
                "timestamptz",
                "timestamp",
                "time",
                "interval",
                "uuid",
                "jsonb",
                "json",
                "bytea",
                "text[]",
            ],
            Dialect::Mysql => &[
                "varchar(255)",
                "char(2)",
                "text",
                "mediumtext",
                "int",
                "bigint",
                "smallint",
                "tinyint(1)",
                "decimal(12,2)",
                "double",
                "float",
                "date",
                "datetime",
                "timestamp",
                "time",
                "json",
                "blob",
            ],
            Dialect::Sqlite => {
                &["TEXT", "INTEGER", "REAL", "NUMERIC", "BLOB", "DATE", "DATETIME", "BOOLEAN", "JSON"]
            }
            Dialect::Duckdb => &[
                "VARCHAR",
                "INTEGER",
                "BIGINT",
                "SMALLINT",
                "HUGEINT",
                "DECIMAL(12,2)",
                "DOUBLE",
                "FLOAT",
                "BOOLEAN",
                "DATE",
                "TIMESTAMP",
                "TIMESTAMPTZ",
                "TIME",
                "INTERVAL",
                "UUID",
                "JSON",
                "BLOB",
                "VARCHAR[]",
            ],
            // NULL is a switch beside them, so none is Nullable(…).
            Dialect::Clickhouse => &[
                "String",
                "LowCardinality(String)",
                "UInt8",
                "UInt32",
                "UInt64",
                "Int32",
                "Int64",
                "Decimal(12, 2)",
                "Float64",
                "Float32",
                "Bool",
                "Date",
                "DateTime",
                "DateTime64(3)",
                "UUID",
                "JSON",
                "Array(String)",
                "Map(String, String)",
                "Enum8('a' = 1)",
                "FixedString(2)",
                "IPv4",
                "IPv6",
            ],
        }
    }

    /// The types an imported table's column can be given.
    pub fn import_types(self) -> &'static [&'static str] {
        match self {
            Dialect::Postgres => &[
                "text",
                "integer",
                "bigint",
                "numeric",
                "boolean",
                "date",
                "timestamp",
                "timestamptz",
                "jsonb",
                "uuid",
            ],
            Dialect::Mysql => &[
                "VARCHAR(255)",
                "TEXT",
                "INT",
                "BIGINT",
                "DECIMAL(12,2)",
                "BOOLEAN",
                "DATE",
                "DATETIME",
                "JSON",
            ],
            Dialect::Sqlite => &["TEXT", "INTEGER", "REAL", "NUMERIC", "BOOLEAN", "DATE", "DATETIME", "JSON"],
            // DECIMAL with its digits said: alone it's three after the point, and the rest
            // rounded away.
            Dialect::Duckdb => &[
                "VARCHAR",
                "INTEGER",
                "BIGINT",
                "DECIMAL(12,2)",
                "DOUBLE",
                "BOOLEAN",
                "DATE",
                "TIMESTAMP",
                "TIMESTAMPTZ",
                "JSON",
                "UUID",
            ],
            Dialect::Clickhouse => &[
                "String",
                "Int32",
                "Int64",
                "UInt64",
                "Decimal(12, 2)",
                "Float64",
                "Bool",
                "Date32",
                "DateTime64(6)",
                "JSON",
                "UUID",
            ],
        }
    }

    /// The type a new table's column is given for what it holds. Text, for numbers that none
    /// of the database's own keeps every digit of: it would round them and say nothing.
    pub fn type_for(self, holds: Holds) -> String {
        let pick = |pg: &str, my: &str, lite: &str, duck: &str, click: &str| {
            match self {
                Dialect::Postgres => pg,
                Dialect::Mysql => my,
                Dialect::Sqlite => lite,
                Dialect::Duckdb => duck,
                Dialect::Clickhouse => click,
            }
            .to_owned()
        };
        match holds {
            Holds::Text => pick("text", "TEXT", "TEXT", "VARCHAR", "String"),
            Holds::ShortText => pick("text", "VARCHAR(255)", "TEXT", "VARCHAR", "String"),
            Holds::Integer => pick("integer", "INT", "INTEGER", "INTEGER", "Int32"),
            Holds::BigInteger => pick("bigint", "BIGINT", "INTEGER", "BIGINT", "Int64"),
            Holds::HugeInteger(n) => match self {
                Dialect::Postgres => "numeric".to_owned(),
                Dialect::Mysql if n.fit(MYSQL_DIGITS.0, 0) => n.decimal(self),
                // SQLite makes one a REAL in any column for numbers.
                Dialect::Mysql | Dialect::Sqlite => self.type_for(Holds::text(n.longest)),
                Dialect::Duckdb if n.fit(DUCKDB_DIGITS, 0) => "HUGEINT".to_owned(),
                Dialect::Duckdb => "BIGNUM".to_owned(),
                Dialect::Clickhouse if n.fit(DUCKDB_DIGITS, 0) => "Int128".to_owned(),
                Dialect::Clickhouse if n.fit(CLICKHOUSE_DIGITS, 0) => "Int256".to_owned(),
                Dialect::Clickhouse => "String".to_owned(),
            },
            Holds::Decimal(n) => {
                let (most, scale) = match self {
                    Dialect::Postgres => return "numeric".to_owned(),
                    Dialect::Sqlite if n.double_or_integer => return "NUMERIC".to_owned(),
                    Dialect::Sqlite => return self.type_for(Holds::text(n.longest)),
                    Dialect::Mysql => MYSQL_DIGITS,
                    Dialect::Duckdb => (DUCKDB_DIGITS, DUCKDB_DIGITS),
                    Dialect::Clickhouse => (CLICKHOUSE_DIGITS, CLICKHOUSE_DIGITS),
                };
                // Written with an exponent, they came from a DOUBLE.
                if n.double && (n.exponent || !n.fit(most, scale)) {
                    pick("double precision", "DOUBLE", "REAL", "DOUBLE", "Float64")
                } else if n.fit(most, scale) {
                    n.decimal(self)
                } else {
                    self.type_for(Holds::text(n.longest))
                }
            }
            Holds::Boolean => pick("boolean", "BOOLEAN", "BOOLEAN", "BOOLEAN", "Bool"),
            Holds::Date => pick("date", "DATE", "DATE", "DATE", "Date32"),
            Holds::Timestamp => pick("timestamp", "DATETIME", "DATETIME", "TIMESTAMP", "DateTime64(6)"),
            Holds::ZonedTimestamp => {
                pick("timestamptz", "DATETIME", "DATETIME", "TIMESTAMPTZ", "DateTime64(6, 'UTC')")
            }
            Holds::Json => pick("jsonb", "JSON", "JSON", "JSON", "JSON"),
            Holds::Uuid => pick("uuid", "CHAR(36)", "TEXT", "UUID", "UUID"),
        }
    }

    /// The methods an index can be built with: the usual one first; none to
    /// pick on SQLite and DuckDB, which have only that.
    pub fn index_methods(self) -> &'static [&'static str] {
        match self {
            Dialect::Postgres => &["btree", "hash", "gin", "gist", "brin"],
            Dialect::Mysql => &["BTREE", "HASH"],
            Dialect::Sqlite | Dialect::Duckdb => &[],
            // To skip parts of a table by, not to find a row.
            Dialect::Clickhouse => &["minmax", "set(100)", "bloom_filter", "text(tokenizer = ngrams(3))"],
        }
    }

    /// The method an index is built with unless another is picked.
    pub fn usual_index_method(self) -> &'static str {
        match self {
            Dialect::Mysql => "BTREE",
            Dialect::Postgres | Dialect::Sqlite => "btree",
            // What it calls its only kind.
            Dialect::Duckdb => "ART",
            Dialect::Clickhouse => "minmax",
        }
    }

    // ---- How its SQL is read ----

    /// `#` starts a comment to the end of the line (MySQL, ClickHouse). ClickHouse's needs a space
    /// or a `!` after it, and refuses any other.
    pub fn hash_comments(self) -> bool {
        match self {
            Dialect::Mysql | Dialect::Clickhouse => true,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb => false,
        }
    }

    /// `//` starts a comment to the end of the line (ClickHouse).
    pub fn slash_comments(self) -> bool {
        match self {
            Dialect::Clickhouse => true,
            // DuckDB's divides.
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => false,
        }
    }

    /// A backslash in a quoted name escapes the next character (ClickHouse).
    pub fn names_escape(self) -> bool {
        match self {
            Dialect::Clickhouse => true,
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => false,
        }
    }

    /// `--` starts a comment only before a space or the end (MySQL).
    pub fn dash_comment_needs_space(self) -> bool {
        match self {
            Dialect::Mysql => true,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// Beyond ASCII's, the spaces it reads as such: DuckDB and ClickHouse have those a web page is
    /// written with, and the others take them for letters.
    pub fn spaces(self, c: Option<char>) -> bool {
        match self {
            Dialect::Duckdb => matches!(
                c,
                Some(
                    '\u{a0}' | '\u{2000}'
                        ..='\u{200b}' | '\u{202f}' | '\u{205f}' | '\u{2060}' | '\u{3000}' | '\u{feff}'
                )
            ),
            Dialect::Clickhouse => matches!(
                c,
                Some(
                    '\u{85}' | '\u{a0}' | '\u{180e}' | '\u{2000}'
                        ..='\u{200d}'
                            | '\u{2028}'
                            | '\u{2029}'
                            | '\u{202f}'
                            | '\u{205f}'
                            | '\u{2060}'
                            | '\u{3000}'
                            | '\u{feff}'
                )
            ),
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => false,
        }
    }

    /// A `--` comment ends at a carriage return too, not only at a new line.
    pub fn return_ends_comment(self) -> bool {
        match self {
            Dialect::Postgres | Dialect::Duckdb => true,
            Dialect::Mysql | Dialect::Sqlite | Dialect::Clickhouse => false,
        }
    }

    /// `/* */` comments nest (PostgreSQL, DuckDB, ClickHouse).
    pub fn nested_comments(self) -> bool {
        match self {
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => true,
            Dialect::Mysql | Dialect::Sqlite => false,
        }
    }

    /// `ANALYZE DELETE …` and `SET STATEMENT … FOR DELETE …` run the DELETE (MariaDB).
    /// Elsewhere an ANALYZE on its own only gathers statistics.
    pub fn runs_wrapped(self) -> bool {
        match self {
            Dialect::Mysql => true,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// `SELECT … INTO t` makes a table (PostgreSQL). MySQL's puts what it reads in a variable
    /// or a file, and the others have none.
    pub fn select_into_makes_table(self) -> bool {
        match self {
            Dialect::Postgres => true,
            Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// `LOAD DATA` fills a table from a file (MySQL, MariaDB). PostgreSQL's and DuckDB's LOAD
    /// brings in an extension.
    pub fn loads_data(self) -> bool {
        match self {
            Dialect::Mysql => true,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// `DELIMITER $$` on a line says what ends a statement from there on (MySQL's and MariaDB's
    /// clients, and what their dumps are written for).
    pub fn delimiter_lines(self) -> bool {
        match self {
            Dialect::Mysql => true,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// What's in `/*! … */` runs, on every version or from the one it names (MySQL, MariaDB).
    pub fn version_comments(self) -> bool {
        match self {
            Dialect::Mysql => true,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// A backslash in a string escapes the next character (MySQL, ClickHouse).
    pub fn backslash_escapes(self) -> bool {
        match self {
            Dialect::Mysql | Dialect::Clickhouse => true,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb => false,
        }
    }

    /// `"…"` is a string, not a quoted name (MySQL).
    pub fn double_quoted_strings(self) -> bool {
        match self {
            Dialect::Mysql => true,
            Dialect::Postgres | Dialect::Sqlite | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// `[…]` quotes a name (SQLite).
    pub fn bracketed_names(self) -> bool {
        match self {
            Dialect::Sqlite => true,
            // Its square brackets are lists.
            Dialect::Postgres | Dialect::Mysql | Dialect::Duckdb | Dialect::Clickhouse => false,
        }
    }

    /// `E'…'` is a string that takes backslash escapes (PostgreSQL, DuckDB).
    pub fn escape_strings(self) -> bool {
        match self {
            Dialect::Postgres | Dialect::Duckdb => true,
            Dialect::Mysql | Dialect::Sqlite | Dialect::Clickhouse => false,
        }
    }

    /// A query can start with FROM, its SELECT left out (DuckDB) or after it (ClickHouse too).
    pub fn from_first(self) -> bool {
        match self {
            Dialect::Duckdb | Dialect::Clickhouse => true,
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => false,
        }
    }

    /// `$$…$$` and `$tag$…$tag$` quote a body (PostgreSQL, DuckDB, ClickHouse).
    pub fn dollar_quotes(self) -> bool {
        match self {
            Dialect::Postgres | Dialect::Duckdb | Dialect::Clickhouse => true,
            Dialect::Mysql | Dialect::Sqlite => false,
        }
    }
}

/// An enum with more values than this is named by how many it has: see [`short_enums`].
const MOST_NAMED: usize = 100;

/// A type with its long enums by how many values they have, `ENUM(9000 values)`. A type on
/// DuckDB and ClickHouse holds all of them, which no column of ours is wide enough for, and a list that long
/// is likely to have been made from rows, which the AI never sees (AI-5).
pub(crate) fn short_enums(type_name: &str) -> String {
    const STARTS: [&str; 3] = ["enum(", "enum8(", "enum16("];
    let starts = |rest: &str| {
        let is = |s: &&str| rest.get(..s.len()).is_some_and(|r| r.eq_ignore_ascii_case(s));
        STARTS.iter().find(|s| is(s)).map(|s| s.len())
    };
    let mut out = String::with_capacity(type_name.len().min(1000));
    let mut rest = type_name;
    while let Some(c) = rest.chars().next() {
        if c == '"' {
            // A struct's field, whatever it's called.
            let end = rest[1..].find('"').map_or(rest.len(), |at| at + 2);
            out.push_str(&rest[..end]);
            rest = &rest[end..];
        } else if let Some(start) = starts(rest) {
            out.push_str(&rest[..start]);
            rest = &rest[start..];
            let (mut values, mut end, mut inside, mut escaped) = (1, rest.len(), false, false);
            for (at, c) in rest.char_indices() {
                match c {
                    // ClickHouse has a backslash before one. DuckDB writes it as it is, and never
                    // before the quote that ends a value: that's doubled then too.
                    _ if escaped => escaped = false,
                    '\\' if inside && start > "enum(".len() => escaped = true,
                    // A quote in a value is written twice, which goes out and in again.
                    '\'' => inside = !inside,
                    ',' if !inside => values += 1,
                    ')' if !inside => {
                        end = at;
                        break;
                    }
                    _ => {}
                }
            }
            if values > MOST_NAMED {
                out.push_str(&format!("{values} values"));
            } else {
                out.push_str(&rest[..end]);
            }
            rest = &rest[end..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// SQLite's text, and no less of it than its first `n` characters. Its own `substr` ends at a
/// zero character, as if the text did (until 2026-12-25 a cell showed `a` for `a`, zero, `b`),
/// so long text is cut as bytes, of which no character has more than four. That's not to be done
/// where the file keeps text as UTF-16, which SQLite only turns into UTF-8 as text.
fn text_start(q: &str, n: usize) -> String {
    let bytes = 4 * n;
    format!(
        "CASE WHEN octet_length({q}) > {bytes} AND octet_length('a') = 1 \
         THEN substr(CAST({q} AS BLOB), 1, {bytes}) ELSE {q} END"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Dialect; 5] =
        [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse];

    #[test]
    fn names_are_quoted_and_qualified_as_each_database_has_them() {
        assert_eq!(
            ALL.map(|d| d.quote("or\"de`rs")),
            ["\"or\"\"de`rs\"", "`or\"de``rs`", "\"or\"\"de`rs\"", "\"or\"\"de`rs\"", "`or\"de``rs`"]
        );
        assert_eq!(
            ALL.map(|d| d.in_schema(Some("app"), "orders")),
            ["\"app\".\"orders\"", "`app`.`orders`", "\"orders\"", "\"app\".\"orders\"", "`app`.`orders`"]
        );
        assert_eq!(
            ALL.map(|d| d.in_schema(None, "orders")),
            ["\"orders\"", "`orders`", "\"orders\"", "\"orders\"", "`orders`"]
        );
        // Bare where it can be; PostgreSQL would fold the capitals.
        assert_eq!(
            ALL.map(|d| d.identifier("Orders")),
            ["\"Orders\"", "Orders", "Orders", "Orders", "Orders"]
        );
        assert_eq!(
            ALL.map(|d| d.identifier("order")),
            ["\"order\"", "`order`", "\"order\"", "\"order\"", "`order`"]
        );
        assert_eq!(ALL.map(|d| d.identifier("line_items")), ["line_items"; 5]);
        // A backslash in a name escapes here, and only ClickHouse's bare names are all ASCII.
        assert_eq!(Dialect::Clickhouse.quote("a\\b`c"), "`a\\\\b``c`");
        assert_eq!(ALL.map(|d| d.identifier("größe")).last().unwrap(), "`größe`");
        // Only DuckDB keeps this one for itself.
        assert_eq!(Dialect::Duckdb.identifier("Summarize"), "\"Summarize\"");
        assert_eq!(Dialect::Sqlite.identifier("summarize"), "summarize");
        assert_eq!(ALL.map(Dialect::home_schema), [Some("public"), None, None, Some("main"), None]);
    }

    #[test]
    fn values_and_parameters_are_written_as_each_database_reads_them() {
        assert_eq!(
            ALL.map(|d| d.text_literal("it's a \\ path")),
            [
                "'it''s a \\ path'",
                "'it''s a \\\\ path'",
                "'it''s a \\ path'",
                "'it''s a \\ path'",
                "'it''s a \\\\ path'"
            ]
        );
        assert_eq!(Dialect::Duckdb.text_literal("a\0b"), "('a' || chr(0) || 'b')");
        assert_eq!(Dialect::Sqlite.text_literal("a'\0é"), "CAST(X'612700C3A9' AS TEXT)");
        for number in ["0", "-1.5e3", ".5", &"9".repeat(38)] {
            assert_eq!(ALL.map(|d| d.bare_number(number))[..4], [true; 4], "{number}");
        }
        // Whole and short enough is what ClickHouse takes for just what it says.
        let click = ["0", "-15", &"9".repeat(18), "1.5", "1e3", &"9".repeat(19)];
        let taken = click.map(|number| Dialect::Clickhouse.bare_number(number));
        assert_eq!(taken, [true, true, true, false, false, false]);
        for name in ["NaN", "Infinity", "-inf", "", "1,200", "0x1F"] {
            assert_eq!(ALL.map(|d| d.bare_number(name)), [false; 5], "{name}");
        }
        assert_eq!(ALL.map(|d| d.bare_number(&"9".repeat(39))), [true, true, true, false, false]);
        assert_eq!(
            ALL.map(|d| d.bytes_literal("")),
            [
                None,
                Some("''".to_owned()),
                Some("X''".to_owned()),
                Some("X''".to_owned()),
                Some("X''".to_owned())
            ]
        );
        assert_eq!(
            ALL.map(|d| d.bytes_literal("00FF")),
            [
                None,
                Some("0x00FF".into()),
                Some("X'00FF'".into()),
                Some("X'00FF'".into()),
                Some("X'00FF'".into())
            ]
        );
        assert_eq!(
            ALL.map(|d| d.parameter(2, Some("int8"))),
            ["CAST($2 AS int8)", "?", "?", "CAST($2 AS int8)", "CAST({p2:String} AS int8)"]
        );
        assert_eq!(ALL.map(|d| d.parameter(2, None)), ["$2", "?", "?", "$2", "{p2:UInt64}"]);
    }

    #[test]
    fn values_are_read_as_text() {
        assert_eq!(
            ALL.map(|d| d.as_text("x")),
            [
                "x::text",
                "CAST(x AS CHAR CHARACTER SET utf8mb4)",
                "CAST(x AS TEXT)",
                "CAST(x AS VARCHAR)",
                "toString(x)"
            ]
        );
        assert_eq!(
            ALL.map(|d| d.text_prefix("t", 9)),
            ["left(t, 9)", "LEFT(t, 9)", "substr(t, 1, 9)", "left(t, 9)", "leftUTF8(t, 9)"]
        );
        assert_eq!(
            ALL.map(|d| d.text_length("t")),
            ["char_length(t)::int8", "CHAR_LENGTH(t)", "length(t)", "length(t)", "lengthUTF8(t)"]
        );
    }

    #[test]
    fn sqlite_s_columns_of_anything_keep_a_value_as_it_s_written() {
        let of = |type_name: &str| Column::for_tests("c", type_name, false);
        for type_name in ["", "  ", "BLOB", "blob(20)", "LongBlob", "ANY", "any"] {
            assert!(Dialect::Sqlite.keeps_as_written(&of(type_name)), "{type_name:?}");
            for d in [Dialect::Postgres, Dialect::Mysql, Dialect::Duckdb, Dialect::Clickhouse] {
                assert!(!d.keeps_as_written(&of(type_name)), "{d:?} {type_name:?}");
            }
        }
        // Each of these makes one of text or numbers, if only by a word in it.
        for type_name in [
            "INTEGER",
            "TEXT",
            "REAL",
            "NUM",
            "NUMERIC(10,2)",
            "DATE",
            "BOOLEAN",
            "BINARY(16)",
            "VARBINARY",
            "JSON",
            "STRING",
            "ANYTHING",
            "TEXT BLOB",
            "blob_pointer",
        ] {
            assert!(!Dialect::Sqlite.keeps_as_written(&of(type_name)), "{type_name:?}");
        }
    }

    #[test]
    fn statements_start_as_each_database_has_them() {
        assert_eq!(
            ALL.map(|d| d.offset_without_limit(40)),
            [
                "OFFSET 40",
                "LIMIT 18446744073709551615 OFFSET 40",
                "LIMIT -1 OFFSET 40",
                "OFFSET 40",
                "OFFSET 40"
            ]
        );
        assert_eq!(
            ALL.map(Dialect::begin_read_only),
            ["BEGIN READ ONLY", "START TRANSACTION READ ONLY", "BEGIN", "BEGIN TRANSACTION READ ONLY", ""]
        );
        assert_eq!(
            ALL.map(|d| d.explain("SELECT 1")),
            [
                "EXPLAIN (FORMAT TEXT) SELECT 1",
                "EXPLAIN SELECT 1",
                "EXPLAIN QUERY PLAN SELECT 1",
                "EXPLAIN (FORMAT TEXT) SELECT 1",
                "EXPLAIN PLAN indexes = 1 SELECT 1"
            ]
        );
        assert_eq!(ALL.map(Dialect::like_any_case), ["ILIKE", "LIKE", "LIKE", "ILIKE", "ILIKE"]);
        assert_eq!(
            ALL.map(|d| d.identity_column("id", "it's", &["other_id_seq".into()]).1),
            [
                "\"id\" bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY",
                "`id` BIGINT AUTO_INCREMENT PRIMARY KEY",
                "\"id\" INTEGER PRIMARY KEY",
                "\"id\" BIGINT PRIMARY KEY DEFAULT nextval('\"it''s_id_seq\"')",
                "`id` UInt64"
            ]
        );
        // One is there still from a table that's gone.
        let left = ["People_id_seq".into(), "people_id_seq1".into()];
        assert_eq!(
            ALL.map(|d| d.identity_column("id", "people", &left).0),
            [None, None, None, Some("CREATE SEQUENCE \"people_id_seq2\"".to_owned()), None]
        );
    }

    #[test]
    fn a_new_table_s_types_and_index_methods_are_each_database_s_own() {
        let decimal =
            Holds::Decimal(Digits { before: 2, after: 2, double_or_integer: true, ..Default::default() });
        assert_eq!(
            ALL.map(|d| d.type_for(decimal)),
            ["numeric", "DECIMAL(4,2)", "NUMERIC", "DECIMAL(4,2)", "Decimal(4, 2)"]
        );
        assert_eq!(ALL.map(|d| d.type_for(Holds::Uuid)), ["uuid", "CHAR(36)", "TEXT", "UUID", "UUID"]);
        assert_eq!(
            ALL.map(|d| d.type_for(Holds::ZonedTimestamp)),
            ["timestamptz", "DATETIME", "DATETIME", "TIMESTAMPTZ", "DateTime64(6, 'UTC')"]
        );
        assert_eq!(ALL.map(|d| d.column_types()[0]), ["text", "varchar(255)", "TEXT", "VARCHAR", "String"]);
        assert_eq!(ALL.map(|d| d.index_methods().len()), [5, 2, 0, 0, 4]);
        assert_eq!(ALL.map(Dialect::usual_index_method), ["btree", "BTREE", "btree", "ART", "minmax"]);
        assert_eq!(Dialect::Postgres.type_label("timestamp(3) with time zone[]"), "timestamptz(3)[]");
        assert_eq!(Dialect::Mysql.type_label("varchar(255)"), "varchar(255)");
        assert_eq!(
            Dialect::Duckdb.type_label("STRUCT(a TIMESTAMP WITH TIME ZONE, b TIME WITH TIME ZONE[])"),
            "STRUCT(a TIMESTAMPTZ, b TIMETZ[])"
        );
    }

    #[test]
    fn each_database_s_sql_is_read_by_its_own_rules() {
        let rules = |d: Dialect| {
            [
                d.hash_comments(),
                d.dash_comment_needs_space(),
                d.nested_comments(),
                d.backslash_escapes(),
                d.double_quoted_strings(),
                d.bracketed_names(),
                d.escape_strings(),
                d.dollar_quotes(),
                d.folds_bare_names(),
                d.return_ends_comment(),
                d.slash_comments(),
                d.names_escape(),
            ]
        };
        assert_eq!(
            rules(Dialect::Postgres),
            [false, false, true, false, false, false, true, true, true, true, false, false]
        );
        assert_eq!(
            rules(Dialect::Mysql),
            [true, true, false, true, true, false, false, false, false, false, false, false]
        );
        assert_eq!(
            rules(Dialect::Clickhouse),
            [true, false, true, true, false, false, false, true, false, false, true, true]
        );
        assert_eq!(
            rules(Dialect::Duckdb),
            [false, false, true, false, false, false, true, true, false, true, false, false]
        );
        assert_eq!(ALL.map(Dialect::from_first), [false, false, false, true, true]);
        assert_eq!(ALL.map(|d| d.version_comments()), ALL.map(|d| d == Dialect::Mysql));
        assert_eq!(
            rules(Dialect::Sqlite),
            [false, false, false, false, false, true, false, false, false, false, false, false]
        );
    }

    #[test]
    fn a_long_enum_is_named_by_how_many_values_it_has() {
        let values = |n: usize| (0..n).map(|i| format!("'it''s, ({i})'")).collect::<Vec<_>>().join(", ");
        for whole in [
            "INTEGER".to_owned(),
            "enum('a','it''s, (b)','')".to_owned(),
            format!("ENUM({})", values(MOST_NAMED)),
            // Only an enum's are left out, whatever a field is called.
            format!(
                "STRUCT(\"enum(\" INTEGER, \"é)\" VARCHAR[], c DECIMAL(10,2), {})",
                ", d DATE".repeat(200)
            ),
            "ENUM(".to_owned(),
            "\"".to_owned(),
        ] {
            assert_eq!(short_enums(&whole), whole);
        }
        assert_eq!(short_enums(&format!("ENUM({})", values(5000))), "ENUM(5000 values)");
        assert_eq!(
            short_enums(&format!("STRUCT(a ENUM('x', ')'), b ENUM({})[], c DATE)", values(101))),
            "STRUCT(a ENUM('x', ')'), b ENUM(101 values)[], c DATE)"
        );
    }

    #[test]
    fn a_time_in_json_is_seen() {
        for json in [
            r#""2026-12-27""#,
            r#"{"at": "2026-12-27 10:00:00.000000"}"#,
            r#"["10:00:00.000000"]"#,
            r#"["-838:59:59.000000"]"#,
            r#"{"b": "base64:type15:AP8="}"#,
        ] {
            assert!(shows_a_time_or_bytes(json), "{json}");
        }
        for json in
            ["2026", "[2026, 12]", r#"{"a": 1, "b": "new"}"#, r#""+44 20-7946""#, r#""12-27""#, "", "\""]
        {
            assert!(!shows_a_time_or_bytes(json), "{json}");
        }
    }
}
