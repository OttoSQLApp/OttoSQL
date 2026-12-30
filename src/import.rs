//! Reading a CSV or TSV file to import (proposal 22, WS-13), and what can be
//! told about its values before anything is written: whether each fits a
//! column's type, and what type a new table's column should have. It knows
//! nothing of databases beyond type names.
//!
//! Files are UTF-8. Excel writes plain CSV as Windows-1252, so a file that
//! isn't UTF-8 can be read that way when asked; UTF-16 can't be read at all.

use crate::db::browse::{self, Dialect};
use crate::db::can::Can;
use crate::db::dialect::{Digits, Holds, unwrapped};
use crate::export::Separator;

/// How the file's bytes are read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Encoding {
    Utf8,
    Windows1252,
}

/// What reads as NULL in the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NullIs {
    /// A field with nothing in it; `""` is empty text, as export writes it.
    Empty,
    /// The word NULL, unquoted.
    Word,
    /// `\N`, as PostgreSQL's COPY and MySQL's dumps write it.
    BackslashN,
    /// Nothing: an empty field is empty text.
    Nothing,
}

impl NullIs {
    pub const ALL: [NullIs; 4] = [NullIs::Empty, NullIs::Word, NullIs::BackslashN, NullIs::Nothing];

    pub fn name(self) -> &'static str {
        match self {
            NullIs::Empty => "An empty field",
            NullIs::Word => "The word NULL",
            NullIs::BackslashN => "\\N",
            NullIs::Nothing => "Nothing",
        }
    }

    fn is_null(self, field: &str, quoted: bool) -> bool {
        !quoted
            && match self {
                NullIs::Empty => field.is_empty(),
                NullIs::Word => field == "NULL",
                NullIs::BackslashN => field == "\\N",
                NullIs::Nothing => false,
            }
    }
}

/// Whether the bytes start as UTF-16 does, which can't be read here.
pub fn is_utf16(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF])
}

pub fn is_utf8(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok()
}

/// The file as text, without a byte-order mark.
pub fn decode(bytes: &[u8], encoding: Encoding) -> String {
    match encoding {
        Encoding::Utf8 => {
            let text = String::from_utf8_lossy(bytes);
            text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned()
        }
        Encoding::Windows1252 => bytes.iter().map(|b| windows_1252(*b)).collect(),
    }
}

/// A Windows-1252 byte as a character: Latin-1, but for 0x80–0x9F.
fn windows_1252(b: u8) -> char {
    const HIGH: [u16; 32] = [
        0x20AC, 0x0081, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039,
        0x0152, 0x008D, 0x017D, 0x008F, 0x0090, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
        0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x009D, 0x017E, 0x0178,
    ];
    match b {
        0x80..=0x9F => char::from_u32(u32::from(HIGH[usize::from(b - 0x80)])).unwrap_or('\u{fffd}'),
        _ => char::from(b),
    }
}

/// The separator the first lines use most steadily: the one every line has
/// the same number of, most of. Tabs win a tie, then commas.
pub fn sniff(text: &str) -> Separator {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).take(10).collect();
    let mut best = (Separator::Comma, 0usize);
    for separator in [Separator::Tab, Separator::Comma, Separator::Semicolon] {
        let c = separator_char(separator);
        let counts: Vec<usize> = lines.iter().map(|l| outside_quotes(l, c)).collect();
        let Some(&first) = counts.first() else { continue };
        let steady = counts.iter().all(|n| *n == first);
        let score = if steady { first } else { counts.iter().copied().min().unwrap_or(0) };
        if score > best.1 {
            best = (separator, score);
        }
    }
    best.0
}

fn separator_char(s: Separator) -> char {
    match s {
        Separator::Comma => ',',
        Separator::Tab => '\t',
        Separator::Semicolon => ';',
    }
}

/// How many times `c` comes outside double quotes in a line.
fn outside_quotes(line: &str, c: char) -> usize {
    let mut quoted = false;
    line.chars()
        .filter(|ch| {
            if *ch == '"' {
                quoted = !quoted;
            }
            !quoted && *ch == c
        })
        .count()
}

/// The file's records, each a list of fields (RFC 4180: fields in double
/// quotes may hold the separator, line breaks and doubled quotes), after
/// skipping `skip` lines at the top. `None` is a field that reads as NULL.
pub fn records(text: &str, separator: Separator, null: NullIs, skip: usize) -> Vec<Vec<Option<String>>> {
    let c = separator_char(separator);
    let mut rest = text;
    for _ in 0..skip {
        match rest.find('\n') {
            Some(at) => rest = &rest[at + 1..],
            None => rest = "",
        }
    }
    let mut out = Vec::new();
    let mut record: Vec<Option<String>> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut chars = rest.chars().peekable();
    let finish = |field: &mut String, quoted: &mut bool, record: &mut Vec<Option<String>>| {
        let value = std::mem::take(field);
        record.push(if null.is_null(&value, *quoted) { None } else { Some(value) });
        *quoted = false;
    };
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() && !quoted => {
                in_quotes = true;
                quoted = true;
            }
            _ if ch == c => finish(&mut field, &mut quoted, &mut record),
            '\r' | '\n' => {
                if ch == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                finish(&mut field, &mut quoted, &mut record);
                // A blank line is no record.
                if !(record.len() == 1 && record[0].as_deref().is_none_or(str::is_empty)) {
                    out.push(std::mem::take(&mut record));
                }
                record.clear();
            }
            _ => field.push(ch),
        }
    }
    if !field.is_empty() || quoted || !record.is_empty() {
        finish(&mut field, &mut quoted, &mut record);
        out.push(record);
    }
    out
}

/// Whether a first record looks like the columns' names: every field filled,
/// none of them a number, none twice.
pub fn looks_like_names(first: &[Option<String>]) -> bool {
    let names: Vec<&str> = first.iter().filter_map(|v| v.as_deref()).map(str::trim).collect();
    names.len() == first.len()
        && names.iter().all(|n| !n.is_empty() && n.parse::<f64>().is_err())
        && names.iter().enumerate().all(|(i, n)| !names[..i].iter().any(|m| m.eq_ignore_ascii_case(n)))
}

/// Whether a file's column goes by a table's column's name: the same but for
/// case, spaces and dashes.
pub fn same_name(file: &str, column: &str) -> bool {
    let plain = |s: &str| s.trim().to_lowercase().replace([' ', '-'], "_");
    plain(file) == plain(column)
}

/// What a column takes, as far as its values can be checked here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Class {
    Integer,
    Decimal,
    /// A number, nan or inf (ClickHouse's, which its exports have in words).
    Float,
    Bool,
    Date,
    Time,
    Timestamp,
    Json,
    Uuid,
    /// Text, up to so many characters.
    Text(Option<usize>),
    /// One of these words (MySQL's and DuckDB's ENUM).
    OneOf(Vec<String>),
    /// Anything: the database decides.
    Other,
}

/// What a column's type takes, from its name as the database gives it.
/// Where types aren't enforced (SQLite), text of any length, whatever its
/// type says.
pub fn class(d: Dialect, type_name: &str) -> Class {
    let class = match d {
        Dialect::Clickhouse => clickhouse_class(type_name),
        Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite | Dialect::Duckdb => class_of(type_name),
    };
    match class {
        Class::Text(Some(_)) if !Can::of(d).typed_columns => Class::Text(None),
        class => class,
    }
}

/// ClickHouse's names, by what's in what's round them. Lists and the rest are for the server to
/// say, which is asked about every value that may not stay as it is.
fn clickhouse_class(type_name: &str) -> Class {
    let t = unwrapped(type_name);
    match t.split('(').next().unwrap_or(t) {
        "Bool" => Class::Bool,
        "Date" | "Date32" => Class::Date,
        "DateTime" | "DateTime64" => Class::Timestamp,
        "Time" | "Time64" => Class::Time,
        "JSON" => Class::Json,
        "UUID" => Class::Uuid,
        "Enum8" | "Enum16" => Class::OneOf(words(t, Dialect::Clickhouse)),
        "String" | "FixedString" => Class::Text(None),
        "Float32" | "Float64" | "BFloat16" => Class::Float,
        name if name.starts_with("Decimal") => Class::Decimal,
        name => {
            let bits = name.strip_prefix("UInt").or_else(|| name.strip_prefix("Int"));
            if bits.is_some_and(digits) { Class::Integer } else { Class::Other }
        }
    }
}

fn class_of(type_name: &str) -> Class {
    let type_name = type_name.trim();
    let t = type_name.to_ascii_lowercase();
    let after = |prefix: &str| t.strip_prefix(prefix).filter(|r| r.is_empty() || r.starts_with(['(', ' ']));
    let length = |rest: &str| rest.trim().strip_prefix('(')?.split(')').next()?.trim().parse::<usize>().ok();
    if !t.ends_with("[]") && after("enum").is_some() {
        return Class::OneOf(words(type_name, Dialect::Mysql));
    }
    if t.ends_with("[]") || t.contains("range") {
        return Class::Other;
    }
    const INTEGERS: [&str; 22] = [
        "int",
        "integer",
        "int2",
        "int4",
        "int8",
        "smallint",
        "bigint",
        "tinyint",
        "mediumint",
        "serial",
        "bigserial",
        "smallserial",
        "serial4",
        "serial8",
        "serial2",
        // DuckDB's.
        "hugeint",
        "bignum",
        "utinyint",
        "usmallint",
        "uinteger",
        "ubigint",
        "uhugeint",
    ];
    if INTEGERS.iter().any(|p| after(p).is_some()) {
        return Class::Integer;
    }
    if browse::is_numeric(&t) {
        return Class::Decimal;
    }
    if t == "bool" || t == "boolean" {
        return Class::Bool;
    }
    if t == "json" || t == "jsonb" {
        return Class::Json;
    }
    if t == "uuid" {
        return Class::Uuid;
    }
    if after("date").is_some() {
        return Class::Date;
    }
    // DuckDB has them to the second, too, and to a thousandth and a billionth: `timestamp_ns`.
    if after("datetime").is_some()
        || t == "timestamptz"
        || after("timestamp").is_some()
        || t.starts_with("timestamp_")
    {
        return Class::Timestamp;
    }
    if after("time").is_some() || t == "timetz" {
        return Class::Time;
    }
    for prefix in ["character varying", "varchar", "nvarchar", "character", "char", "nchar"] {
        if let Some(rest) = after(prefix) {
            return Class::Text(length(rest));
        }
    }
    if browse::is_textual(&t) { Class::Text(None) } else { Class::Other }
}

/// The words in quotes in a type: `ENUM('a', 'it''s')` has two. ClickHouse writes the last as
/// `'it\'s'`.
pub(crate) fn words(type_name: &str, d: Dialect) -> Vec<String> {
    let mut words = Vec::new();
    let mut rest = type_name.chars().peekable();
    while let Some(c) = rest.next() {
        if c != '\'' {
            continue;
        }
        let mut word = String::new();
        while let Some(c) = rest.next() {
            let escaped = c == '\\' && d == Dialect::Clickhouse;
            if c == '\'' && rest.next_if_eq(&'\'').is_none() {
                break;
            }
            word.push(if escaped { rest.next().unwrap_or(c) } else { c });
        }
        words.push(word);
    }
    words
}

/// Why a value doesn't fit a column.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Misfit {
    NotNumber,
    NotWhole,
    NotBool,
    NotDate,
    NotTime,
    NotTimestamp,
    NotJson,
    NotUuid,
    TooLong(usize),
    NotListed,
    NotBytes,
    NotBits,
    /// Its column holds values of several types, and a file doesn't say which.
    NoType,
    /// The server would keep something else than what's written; the column's type.
    NotKept(String),
}

impl Misfit {
    /// What the rows are, after "3 rows ".
    pub fn phrase(&self, rows: usize) -> String {
        let (are, is) = if rows == 1 { ("isn't", "is") } else { ("aren't", "are") };
        match self {
            Misfit::NotNumber => format!("{are} numbers"),
            Misfit::NotWhole => format!("{are} whole numbers"),
            Misfit::NotBool => format!("{are} true or false"),
            Misfit::NotDate => format!("{are} dates as YYYY-MM-DD"),
            Misfit::NotTime => format!("{are} times as HH:MM:SS"),
            Misfit::NotTimestamp => format!("{are} dates and times as YYYY-MM-DD HH:MM:SS"),
            Misfit::NotJson => format!("{are} JSON"),
            Misfit::NotUuid => format!("{are} UUIDs"),
            Misfit::TooLong(n) => format!("{is} longer than {n} characters"),
            Misfit::NotListed => format!("{are} among its values"),
            Misfit::NotBytes => format!("{are} bytes as 0xAB"),
            Misfit::NotKept(t) => format!("{} fit {t}", if rows == 1 { "doesn't" } else { "don't" }),
            Misfit::NotBits => format!("{are} bits as 0, 1 or 0x1F"),
            Misfit::NoType => {
                let (it, are) = if rows == 1 { ("it", "is") } else { ("they", "are") };
                format!("can't say which of the column's types {it} {are}")
            }
        }
    }
}

/// Why `value` won't go into a column of this class, if it won't.
pub fn misfit(d: Dialect, class: &Class, value: &str) -> Option<Misfit> {
    let v = value.trim();
    let fits = match class {
        Class::Integer => whole(v),
        Class::Decimal => number(v),
        Class::Float => number(v) || (v.parse::<f64>().is_ok() && !v.contains(|c: char| c.is_ascii_digit())),
        Class::Bool => boolean(d, v).is_some(),
        Class::Date => date(v),
        Class::Time => time(v),
        Class::Timestamp => timestamp(v),
        Class::Json => serde_json::from_str::<serde::de::IgnoredAny>(value).is_ok(),
        Class::Uuid => uuid(v),
        Class::Text(Some(n)) => value.chars().count() <= *n,
        Class::OneOf(words) => match d {
            Dialect::Duckdb | Dialect::Clickhouse => words.iter().any(|w| w == value),
            Dialect::Postgres | Dialect::Mysql | Dialect::Sqlite => {
                words.iter().any(|w| w.eq_ignore_ascii_case(v))
            }
        },
        Class::Text(None) | Class::Other => true,
    };
    if fits {
        return None;
    }
    Some(match class {
        Class::Integer if number(v) => Misfit::NotWhole,
        Class::Integer | Class::Decimal | Class::Float => Misfit::NotNumber,
        Class::Bool => Misfit::NotBool,
        Class::Date => Misfit::NotDate,
        Class::Time => Misfit::NotTime,
        Class::Timestamp => Misfit::NotTimestamp,
        Class::Json => Misfit::NotJson,
        Class::Uuid => Misfit::NotUuid,
        Class::Text(n) => Misfit::TooLong(n.unwrap_or(0)),
        Class::OneOf(_) | Class::Other => Misfit::NotListed,
    })
}

/// A value as a database prints it, for finding it there: whole numbers
/// without signs or leading zeros, UUIDs in lowercase.
pub fn canonical(class: &Class, value: &str) -> String {
    match class {
        Class::Integer => value.trim().parse::<i128>().map_or_else(|_| value.to_owned(), |n| n.to_string()),
        Class::Uuid => value.trim().to_ascii_lowercase(),
        _ => value.to_owned(),
    }
}

pub(crate) fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn whole(v: &str) -> bool {
    digits(v.strip_prefix(['-', '+']).unwrap_or(v))
}

/// Digits with a point and an exponent, as every database reads a number: no
/// thousands commas, currency or words.
pub(crate) fn number(v: &str) -> bool {
    let v = v.strip_prefix(['-', '+']).unwrap_or(v);
    let (mantissa, exponent) = match v.find(['e', 'E']) {
        Some(at) => (&v[..at], Some(&v[at + 1..])),
        None => (v, None),
    };
    let (int, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let ok_part = |s: &str| s.is_empty() || digits(s);
    (!int.is_empty() || !fraction.is_empty())
        && ok_part(int)
        && ok_part(fraction)
        && exponent.is_none_or(whole)
}

/// Whether digits start with a zero that a number of theirs wouldn't have: `007` and `00.5`,
/// not `0` or `0.5`. A code, a phone number or a ZIP, which as a number would lose it.
fn padded(v: &str) -> bool {
    let v = v.strip_prefix(['-', '+']).unwrap_or(v).as_bytes();
    v.first() == Some(&b'0') && v.get(1).is_some_and(u8::is_ascii_digit)
}

/// Whether this is a phone number as it's written for calling from anywhere, `+447700900123`,
/// which as a number would lose its `+`: a country's code, which never starts with a zero, then
/// the number, at most 15 digits together and at least the 7 of the smallest countries'.
fn phone(v: &str) -> bool {
    v.strip_prefix('+').is_some_and(|v| digits(v) && !v.starts_with('0') && (7..=15).contains(&v.len()))
}

/// Whether a number says its column is of amounts, whatever else looks like a phone number
/// there: a sign, as changes have, or a part of one. Not -1, which some write for none.
fn an_amount(v: &str) -> bool {
    !whole(v) || (v.starts_with(['-', '+']) && v != "-1" && !phone(v))
}

/// A number's digits without zeros at either end, and where its point is, counted from the
/// first of them: 12.50 is `125` and 2, and 1e-7 is `1` and -6. Zero has none.
pub(crate) fn significant(v: &str) -> (String, i64) {
    let v = v.strip_prefix(['-', '+']).unwrap_or(v);
    let (mantissa, exponent) = v.split_once(['e', 'E']).unwrap_or((v, "0"));
    // One past what's counted is past any number a database has.
    let exponent =
        exponent.parse::<i64>().unwrap_or(if exponent.starts_with('-') { i64::MIN } else { i64::MAX });
    let (int, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all = format!("{int}{fraction}");
    let digits = all.trim_start_matches('0');
    let point = (int.len() as i64 - (all.len() - digits.len()) as i64).saturating_add(exponent);
    let digits = digits.trim_end_matches('0').to_owned();
    if digits.is_empty() { (digits, 0) } else { (digits, point) }
}

/// Whether a number of eight bytes is this one, to the last digit.
fn a_double(v: &str) -> bool {
    v.parse::<f64>().is_ok_and(|n| n.is_finite() && significant(&format!("{n:e}")) == significant(v))
}

/// Adds a number to what its column needs.
fn count(n: &mut Digits, v: &str) {
    let (digits, point) = significant(v);
    let size = |n: i64| usize::try_from(n).unwrap_or(if n < 0 { 0 } else { usize::MAX });
    n.before = n.before.max(size(point)).max(1);
    // As they're written, 12.50 has two after the point.
    let written = if v.contains(['e', 'E']) { 0 } else { v.split_once('.').map_or(0, |(_, f)| f.len()) };
    n.after = n.after.max(size((digits.len() as i64).saturating_sub(point))).max(written);
    n.exponent |= v.contains(['e', 'E']);
    let double = a_double(v);
    n.double &= double;
    n.double_or_integer &= double || v.parse::<i64>().is_ok();
    n.longest = n.longest.max(v.len());
}

/// What a word means as a boolean, as PostgreSQL reads one; DuckDB doesn't know on and off.
pub(crate) fn boolean(d: Dialect, v: &str) -> Option<bool> {
    match v.to_ascii_lowercase().as_str() {
        "on" | "off" if d == Dialect::Duckdb => None,
        "true" | "t" | "yes" | "y" | "on" | "1" => Some(true),
        "false" | "f" | "no" | "n" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn date(v: &str) -> bool {
    let parts: Vec<&str> = v.split('-').collect();
    let [y, m, d] = parts.as_slice() else { return false };
    let n = |s: &str, len: usize| (s.len() == len && digits(s)).then(|| s.parse::<u32>().ok()).flatten();
    match (n(y, 4), n(m, 2), n(d, 2)) {
        (Some(_), Some(m), Some(d)) => (1..=12).contains(&m) && (1..=31).contains(&d),
        _ => false,
    }
}

fn time(v: &str) -> bool {
    let v = v.split(['+', 'Z']).next().unwrap_or(v);
    let (clock, fraction) = v.split_once('.').unwrap_or((v, "0"));
    let parts: Vec<&str> = clock.split(':').collect();
    let n = |s: &str, max: u32| s.len() == 2 && digits(s) && s.parse::<u32>().is_ok_and(|n| n <= max);
    digits(fraction)
        && match parts.as_slice() {
            [h, m] => n(h, 24) && n(m, 59),
            [h, m, s] => n(h, 24) && n(m, 59) && n(s, 60),
            _ => false,
        }
}

fn timestamp(v: &str) -> bool {
    match v.split_once([' ', 'T']) {
        Some((day, clock)) => {
            // An offset after the time: +02, +02:00, -0530, Z.
            let clock = clock.trim();
            let clock = match clock.rfind(['+', '-']) {
                Some(at) if at > 0 => &clock[..at],
                _ => clock.trim_end_matches('Z'),
            };
            date(day) && time(clock.trim())
        }
        None => date(v),
    }
}

pub(crate) fn uuid(v: &str) -> bool {
    let groups: Vec<&str> = v.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, len)| g.len() == len && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// A new table's column, as worked out from what's in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inferred {
    pub type_name: String,
    pub nullable: bool,
}

/// The type every value fits, narrowest first; text when nothing narrower does, or none keeps
/// what's written.
pub fn infer<'a>(d: Dialect, values: impl Iterator<Item = Option<&'a str>>) -> Inferred {
    let mut nullable = false;
    let (mut ints, mut big, mut numbers, mut bools, mut dates, mut stamps, mut zoned, mut json, mut uuids) =
        (true, false, true, true, true, true, false, true, true);
    let (mut longest, mut any, mut huge) = (0usize, false, false);
    let (mut phones, mut amounts) = (false, false);
    let mut digits = Digits { double: true, double_or_integer: true, ..Default::default() };
    for value in values {
        let Some(v) = value.map(str::trim).filter(|v| !v.is_empty()) else {
            nullable = true;
            continue;
        };
        any = true;
        longest = longest.max(v.chars().count());
        let is_number = number(v) && !padded(v);
        let int = is_number && whole(v);
        ints &= int;
        big |= int && v.parse::<i32>().is_err();
        huge |= int && v.parse::<i64>().is_err();
        numbers &= is_number;
        phones |= phone(v);
        amounts |= is_number && an_amount(v);
        if numbers {
            count(&mut digits, v);
        }
        bools &= !int && boolean(d, v).is_some();
        dates &= date(v);
        stamps &= timestamp(v);
        if timestamp(v) {
            // ASCII, as a timestamp is: after the date, an offset.
            let after = v.get(11..).unwrap_or("");
            zoned |= after.ends_with('Z') || after.contains(['+', '-']);
        }
        json &= (v.starts_with('{') || v.starts_with('['))
            && serde_json::from_str::<serde::de::IgnoredAny>(v).is_ok();
        uuids &= uuid(v);
    }
    let holds = if !any {
        Holds::Text
    } else if numbers && phones && !amounts {
        Holds::text(longest)
    } else if ints {
        match (big, huge) {
            (_, true) => Holds::HugeInteger(digits),
            (true, false) => Holds::BigInteger,
            (false, false) => Holds::Integer,
        }
    } else if numbers {
        Holds::Decimal(digits)
    } else if bools {
        Holds::Boolean
    } else if dates {
        Holds::Date
    } else if stamps {
        if zoned { Holds::ZonedTimestamp } else { Holds::Timestamp }
    } else if json {
        Holds::Json
    } else if uuids {
        Holds::Uuid
    } else {
        Holds::text(longest)
    };
    Inferred { type_name: d.type_for(holds), nullable }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `+` is part of a phone number, and only a sign in a column of changes.
    #[test]
    fn a_plus_is_kept_where_it_is_a_phone_number_s() {
        let text = |values: &[&str]| {
            let inferred = infer(Dialect::Postgres, values.iter().map(|v| Some(*v)));
            inferred.type_name == "text"
        };
        for phones in [
            &["+447700900123"][..],
            // The shortest there are: Niue's, a country's three and four more.
            &["+6834002"],
            &["+447700900123", "447700900456"],
            &["+447700900123", ""],
            // What some write for one they don't have.
            &["+447700900123", "0", "-1"],
            &["-1", "+447700900123"],
        ] {
            assert!(text(phones), "{phones:?}");
        }
        for changes in [
            &["+5", "-3"][..],
            &["+5"],
            &["+250000", "+120"],
            &["+1500000", "-2300000"],
            &["-2300000", "+1500000"],
            &["+1500000", "+12"],
            &["+1500000.50", "+2.25"],
            &["+1500000", "-2300000.75"],
            &["+1.5e7"],
        ] {
            assert!(!text(changes), "{changes:?}");
        }
    }

    /// The type each database is given for each kind of value a column holds.
    #[test]
    fn each_database_names_each_kind_of_column() {
        let long = "x".repeat(300);
        let huge = "9".repeat(66);
        let fine = format!("0.{}1", "0".repeat(39));
        let kinds: [(&[&str], [&str; 5]); 25] = [
            (&[], ["text", "TEXT", "TEXT", "VARCHAR", "String"]),
            (&["1", "22"], ["integer", "INT", "INTEGER", "INTEGER", "Int32"]),
            (&["3000000000"], ["bigint", "BIGINT", "INTEGER", "BIGINT", "Int64"]),
            // Past 64 bits, where a BIGINT refuses it and SQLite rounds it.
            (&["1", "9223372036854775808"], ["numeric", "DECIMAL(19,0)", "TEXT", "HUGEINT", "Int128"]),
            (&["-9223372036854775808"], ["bigint", "BIGINT", "INTEGER", "BIGINT", "Int64"]),
            (&[huge.as_str()], ["numeric", "VARCHAR(255)", "TEXT", "BIGNUM", "Int256"]),
            (&["1.25", "10.5"], ["numeric", "DECIMAL(4,2)", "NUMERIC", "DECIMAL(4,2)", "Decimal(4, 2)"]),
            // 17 digits that are a number of eight bytes, then ones that aren't.
            (
                &["0.30000000000000004", "9007199254740993"],
                ["numeric", "DECIMAL(33,17)", "NUMERIC", "DECIMAL(33,17)", "Decimal(33, 17)"],
            ),
            (
                &["0.1234567890123456789"],
                ["numeric", "DECIMAL(20,19)", "TEXT", "DECIMAL(20,19)", "Decimal(20, 19)"],
            ),
            // Written with an exponent, as a DOUBLE is.
            (&["1.5", "1e-07"], ["numeric", "DOUBLE", "NUMERIC", "DOUBLE", "Float64"]),
            (
                &["0.1234567890123456789", "1e-07"],
                ["numeric", "DECIMAL(20,19)", "TEXT", "DECIMAL(20,19)", "Decimal(20, 19)"],
            ),
            (&[fine.as_str()], ["numeric", "DOUBLE", "NUMERIC", "DOUBLE", "Decimal(41, 40)"]),
            // Codes, not numbers, which would lose their zeros.
            (&["007", "12"], ["text", "VARCHAR(255)", "TEXT", "VARCHAR", "String"]),
            (&["00.5"], ["text", "VARCHAR(255)", "TEXT", "VARCHAR", "String"]),
            // Phone numbers, which would lose their +; then changes, which are numbers.
            (&["+447700900123", "+14155550100"], ["text", "VARCHAR(255)", "TEXT", "VARCHAR", "String"]),
            (&["+5", "-3", "+447700900123"], ["bigint", "BIGINT", "INTEGER", "BIGINT", "Int64"]),
            (&["0", "0.5", "-0.25"], ["numeric", "DECIMAL(3,2)", "NUMERIC", "DECIMAL(3,2)", "Decimal(3, 2)"]),
            (&["true", "false"], ["boolean", "BOOLEAN", "BOOLEAN", "BOOLEAN", "Bool"]),
            (&["2026-11-05"], ["date", "DATE", "DATE", "DATE", "Date32"]),
            (&["2026-11-05 10:00:00"], ["timestamp", "DATETIME", "DATETIME", "TIMESTAMP", "DateTime64(6)"]),
            (
                &["2026-11-05T10:00:00Z"],
                ["timestamptz", "DATETIME", "DATETIME", "TIMESTAMPTZ", "DateTime64(6, 'UTC')"],
            ),
            (&["{\"a\": 1}"], ["jsonb", "JSON", "JSON", "JSON", "JSON"]),
            (&["a1b2c3d4-0000-1111-2222-333344445555"], ["uuid", "CHAR(36)", "TEXT", "UUID", "UUID"]),
            (&["hello"], ["text", "VARCHAR(255)", "TEXT", "VARCHAR", "String"]),
            (&[long.as_str()], ["text", "TEXT", "TEXT", "VARCHAR", "String"]),
        ];
        for (values, names) in kinds {
            let all =
                [Dialect::Postgres, Dialect::Mysql, Dialect::Sqlite, Dialect::Duckdb, Dialect::Clickhouse];
            for (d, name) in all.into_iter().zip(names) {
                assert_eq!(infer(d, values.iter().map(|v| Some(*v))).type_name, name, "{values:?} on {d:?}");
            }
        }
        assert_eq!(
            Dialect::Postgres.import_types().join(" "),
            "text integer bigint numeric boolean date timestamp timestamptz jsonb uuid"
        );
        assert_eq!(
            Dialect::Mysql.import_types().join(" "),
            "VARCHAR(255) TEXT INT BIGINT DECIMAL(12,2) BOOLEAN DATE DATETIME JSON"
        );
        assert_eq!(
            Dialect::Sqlite.import_types().join(" "),
            "TEXT INTEGER REAL NUMERIC BOOLEAN DATE DATETIME JSON"
        );
        assert_eq!(
            Dialect::Duckdb.import_types().join(" "),
            "VARCHAR INTEGER BIGINT DECIMAL(12,2) DOUBLE BOOLEAN DATE TIMESTAMP TIMESTAMPTZ JSON UUID"
        );
        assert_eq!(
            Dialect::Clickhouse.import_types().join(" "),
            "String Int32 Int64 UInt64 Decimal(12, 2) Float64 Bool Date32 DateTime64(6) JSON UUID"
        );
    }

    /// DuckDB rounds away what a DECIMAL has no room for and says nothing, so a new table's
    /// columns have room for every digit there is; and it doesn't know every word for true.
    #[test]
    fn a_new_duckdb_table_has_room_for_every_digit() {
        let t = |values: &[&str]| infer(Dialect::Duckdb, values.iter().map(|v| Some(*v))).type_name;
        let digits = |n: usize| "1".repeat(n);
        assert_eq!(t(&["9223372036854775807"]), "BIGINT");
        assert_eq!(t(&["1", "9223372036854775808"]), "HUGEINT");
        assert_eq!(t(&[&digits(38)]), "HUGEINT");
        assert_eq!(t(&[&digits(39)]), "BIGNUM");
        assert_eq!(t(&["12.5", ".001"]), "DECIMAL(5,3)");
        assert_eq!(t(&[&format!("0.{}", digits(35))]), "DECIMAL(36,35)");
        assert_eq!(t(&[&format!("{}.5", digits(38))]), "VARCHAR");
        assert_eq!(t(&["1.5", "1e-07"]), "DOUBLE", "as DuckDB writes a small one");
        assert_eq!(t(&["yes", "no"]), "BOOLEAN");
        assert_eq!(t(&["on", "off"]), "VARCHAR");
    }

    #[test]
    fn what_a_number_needs_is_counted_from_how_it_s_written() {
        let of = |v: &str| {
            let mut n = Digits { double: true, double_or_integer: true, ..Default::default() };
            count(&mut n, v);
            (n.before, n.after, n.exponent, n.double, n.double_or_integer)
        };
        assert_eq!(of("0"), (1, 0, false, true, true));
        assert_eq!(of("-12.50"), (2, 2, false, true, true));
        assert_eq!(of(".001"), (1, 3, false, true, true));
        assert_eq!(of("1e-07"), (1, 7, true, true, true));
        assert_eq!(of("-1.25E+3"), (4, 0, true, true, true));
        assert_eq!(of("1.2345e2"), (3, 2, true, true, true));
        assert_eq!(of("9007199254740993"), (16, 0, false, false, true), "past what a double counts by one");
        assert_eq!(of("0.1234567890123456789"), (1, 19, false, false, false));
        assert_eq!(of("1e400"), (401, 0, true, false, false), "no double goes so far");
        assert_eq!(of("1e-400"), (1, 400, true, false, false));
        // An exponent past counting has no type, and counts as no number either.
        assert_eq!(of("1e99999999999999999999"), (i64::MAX as usize, 0, true, false, false));
        assert_eq!(of("1e-99999999999999999999").1, i64::MAX as usize);
        for v in ["1e99999999999999999999", "1e-99999999999999999999"] {
            assert_eq!(infer(Dialect::Mysql, [Some(v)].into_iter()).type_name, "VARCHAR(255)");
        }
    }

    #[test]
    fn values_are_checked_against_duckdb_s_types() {
        type Case<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, Misfit)]);
        let cases: &[Case] = &[
            // It would round them.
            ("UTINYINT", &["1", "255"], &[("1.5", Misfit::NotWhole)]),
            ("HUGEINT", &["170141183460469231731687303715884105727"], &[("0.5", Misfit::NotWhole)]),
            ("DOUBLE", &["1e-07", ".5"], &[("1,200", Misfit::NotNumber)]),
            ("BOOLEAN", &["true", "f", "Yes", "0"], &[("on", Misfit::NotBool), ("OFF", Misfit::NotBool)]),
            ("TIMESTAMP_NS", &["2026-10-01 10:00:00.123456789"], &[("yesterday", Misfit::NotTimestamp)]),
            ("TIME WITH TIME ZONE", &["10:00:00+02"], &[("25:00", Misfit::NotTime)]),
            // To the letter, whatever's in them.
            (
                "ENUM('Paid', 'it''s', 'a,b', 'c)', 'orange')",
                &["Paid", "it's", "a,b", "c)", "orange"],
                &[("paid", Misfit::NotListed), (" Paid", Misfit::NotListed), ("a", Misfit::NotListed)],
            ),
            ("VARCHAR", &["anything", ""], &[]),
            // Left to it.
            ("INTEGER[3]", &["[1, 2, 3]", "x"], &[]),
            ("ENUM('a')[]", &["[a]"], &[]),
            ("STRUCT(a INTEGER)", &["{'a': 1}"], &[]),
            ("MAP(VARCHAR, INTEGER)", &["{a=1}"], &[]),
            ("INTERVAL", &["1 day"], &[]),
        ];
        let d = Dialect::Duckdb;
        for (type_name, good, bad) in cases {
            let class = class(d, type_name);
            for v in *good {
                assert_eq!(misfit(d, &class, v), None, "{type_name}: {v}");
            }
            for (v, why) in *bad {
                assert_eq!(misfit(d, &class, v).as_ref(), Some(why), "{type_name}: {v}");
            }
        }
        // MySQL's are as they were, whichever case they're in, and now with a comma too.
        let class = class(Dialect::Mysql, "enum('a,b','it''s','orange')");
        assert_eq!(["A,B", "it's", "orange"].map(|v| misfit(Dialect::Mysql, &class, v)), [None, None, None]);
        assert_eq!(misfit(Dialect::Mysql, &class, "b"), Some(Misfit::NotListed));
        assert_eq!(Misfit::NoType.phrase(1), "can't say which of the column's types it is");
        assert_eq!(Misfit::NoType.phrase(2), "can't say which of the column's types they are");
    }

    fn read(text: &str) -> Vec<Vec<Option<String>>> {
        records(text, sniff(text), NullIs::Empty, 0)
    }

    fn s(v: &str) -> Option<String> {
        Some(v.to_owned())
    }

    #[test]
    fn csv_is_read_as_rfc_4180_has_it() {
        let text = "id,name,note\r\n1,\"Lovelace, Ada\",\"say \"\"hi\"\"\nthere\"\r\n2,,\"\"\n\n3,x,y";
        assert_eq!(
            read(text),
            [
                vec![s("id"), s("name"), s("note")],
                vec![s("1"), s("Lovelace, Ada"), s("say \"hi\"\nthere")],
                vec![s("2"), None, s("")],
                vec![s("3"), s("x"), s("y")],
            ]
        );
        assert_eq!(records("a\nb\n", Separator::Comma, NullIs::Empty, 1), [vec![s("b")]], "a line skipped");
    }

    #[test]
    fn what_reads_as_null_is_chosen() {
        let line = "NULL,\\N,,\"NULL\"\n";
        let as_read = |null| records(line, Separator::Comma, null, 0).remove(0);
        assert_eq!(as_read(NullIs::Empty), [s("NULL"), s("\\N"), None, s("NULL")]);
        assert_eq!(as_read(NullIs::Word), [None, s("\\N"), s(""), s("NULL")], "quoted, it's the word");
        assert_eq!(as_read(NullIs::BackslashN), [s("NULL"), None, s(""), s("NULL")]);
        assert_eq!(as_read(NullIs::Nothing), [s("NULL"), s("\\N"), s(""), s("NULL")]);
    }

    #[test]
    fn the_separator_is_the_one_every_line_has() {
        assert_eq!(sniff("a,b,c\n1,2,3\n"), Separator::Comma);
        assert_eq!(sniff("a\tb\tc\n1\t2,5\t3\n"), Separator::Tab);
        assert_eq!(sniff("name;price\n\"x, y\";2,50\nz;3,10\n"), Separator::Semicolon);
        assert_eq!(sniff(""), Separator::Comma);
    }

    #[test]
    fn excel_s_plain_csv_reads_as_windows_1252() {
        let bytes = b"In\xeas \x80 \x93quoted\x94";
        assert!(!is_utf8(bytes));
        assert_eq!(decode(bytes, Encoding::Windows1252), "Inês € “quoted”");
        assert_eq!(decode("\u{feff}a,b".as_bytes(), Encoding::Utf8), "a,b", "no byte-order mark");
        assert!(is_utf16(&[0xFF, 0xFE, b'a', 0]));
    }

    #[test]
    fn a_first_row_of_names_is_told_from_data() {
        assert!(looks_like_names(&[s("email"), s("full name"), s("mrr")]));
        assert!(!looks_like_names(&[s("1"), s("grace@mail.dev")]));
        assert!(!looks_like_names(&[s("a"), None]));
        assert!(!looks_like_names(&[s("a"), s("A")]));
        assert!(same_name("Signed Up", "signed_up") && same_name("full-name", "FULL_NAME"));
        assert!(!same_name("signup", "signed_up"));
    }

    #[test]
    fn values_are_checked_against_each_type() {
        type Case<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, Misfit)]);
        let cases: &[Case] = &[
            ("integer", &["1", "-42", "+7", "007"], &[("1.5", Misfit::NotWhole), ("n/a", Misfit::NotNumber)]),
            (
                "numeric(10,2)",
                &["499.00", "-1", ".5", "1e3"],
                &[("1,200", Misfit::NotNumber), ("—", Misfit::NotNumber)],
            ),
            ("boolean", &["true", "f", "Yes", "0"], &[("maybe", Misfit::NotBool)]),
            ("date", &["2026-10-01"], &[("01/10/2026", Misfit::NotDate), ("2026-13-01", Misfit::NotDate)]),
            (
                "timestamp with time zone",
                &["2026-10-01 10:00:00+00", "2026-10-01T10:00:00.123Z", "2026-10-01", "2026-10-01 10:00"],
                &[("yesterday", Misfit::NotTimestamp)],
            ),
            ("datetime(3)", &["2026-11-03 10:00:00.123"], &[]),
            ("time", &["10:00", "23:59:59.5"], &[("25:00", Misfit::NotTime)]),
            ("jsonb", &["{\"a\": 1}", "[1, 2]", "3"], &[("{a: 1}", Misfit::NotJson)]),
            ("uuid", &["7F9C24E8-3B12-4FEF-91E0-3A6C8D2A1B5C"], &[("7f9c24e8", Misfit::NotUuid)]),
            ("character varying(5)", &["abcde", "ééééé"], &[("abcdef", Misfit::TooLong(5))]),
            ("enum('starter','growth')", &["growth", "Starter"], &[("premium", Misfit::NotListed)]),
            ("text", &["anything", ""], &[]),
            ("int4range", &["[1,2)"], &[]),
            ("integer[]", &["{1,2}"], &[]),
        ];
        for (type_name, good, bad) in cases {
            let class = class(Dialect::Postgres, type_name);
            for v in *good {
                assert_eq!(misfit(Dialect::Postgres, &class, v), None, "{type_name}: {v}");
            }
            for (v, why) in *bad {
                assert_eq!(misfit(Dialect::Postgres, &class, v).as_ref(), Some(why), "{type_name}: {v}");
            }
        }
        assert_eq!(Misfit::NotNumber.phrase(3), "aren't numbers");
        assert_eq!(Misfit::TooLong(40).phrase(1), "is longer than 40 characters");
        assert_eq!(Misfit::NotBytes.phrase(1), "isn't bytes as 0xAB");
        assert_eq!(Misfit::NotBits.phrase(2), "aren't bits as 0, 1 or 0x1F");
        assert_eq!(canonical(&Class::Integer, "+007"), "7");
        assert_eq!(class(Dialect::Sqlite, "VARCHAR(5)"), Class::Text(None), "SQLite keeps any length");
    }

    #[test]
    fn a_new_table_s_types_come_from_what_s_in_it() {
        let infer_pg = |values: &[Option<&str>]| infer(Dialect::Postgres, values.iter().copied());
        let t = |values: &[Option<&str>]| infer_pg(values).type_name;
        assert_eq!(t(&[Some("1"), Some("2")]), "integer");
        assert_eq!(t(&[Some("1"), Some("3000000000")]), "bigint");
        assert_eq!(t(&[Some("149"), Some("49.5")]), "numeric");
        assert_eq!(t(&[Some("true"), Some("f")]), "boolean");
        assert_eq!(t(&[Some("1"), Some("0")]), "integer", "0 and 1 are numbers first");
        assert_eq!(t(&[Some("2026-10-01")]), "date");
        assert_eq!(t(&[Some("2026-10-01 10:00:00")]), "timestamp");
        assert_eq!(t(&[Some("2026-10-01T10:00:00Z")]), "timestamptz");
        assert_eq!(t(&[Some("{\"a\": 1}")]), "jsonb");
        assert_eq!(t(&[Some("149"), Some("n/a")]), "text");
        assert!(infer_pg(&[Some("x"), None]).nullable);
        assert!(!infer_pg(&[Some("x")]).nullable);
        let my = |values: &[Option<&str>]| infer(Dialect::Mysql, values.iter().copied()).type_name;
        assert_eq!(my(&[Some("499.00"), Some("12.5")]), "DECIMAL(5,2)");
        assert_eq!(my(&[Some("x")]), "VARCHAR(255)");
        let long = "x".repeat(300);
        assert_eq!(my(&[Some(long.as_str())]), "TEXT");
    }
}
